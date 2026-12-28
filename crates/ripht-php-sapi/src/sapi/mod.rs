//! Core PHP SAPI lifecycle management, configuration, and execution entry
//! points ([`Engine`], [`Executor`], [`SapiConfig`], and [`native`]).
//!
//! Handles PHP module startup/shutdown (MINIT/MSHUTDOWN), SAPI callbacks,
//! single-caller serialization for non-ZTS PHP, and CGI/1.1 meta-variables
//! ([RFC 3875](https://datatracker.ietf.org/doc/html/rfc3875), including
//! `GATEWAY_INTERFACE = CGI/1.1`).

use std::ffi::{CStr, CString, OsString};
use std::os::raw::c_int;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread::ThreadId;

use thiserror::Error;

#[cfg(feature = "tracing")]
use tracing::{error, info, trace};

mod callbacks;
#[cfg(test)]
pub(crate) use callbacks::tests as callback_tests;
mod compile_transform;
/// SAPI startup configuration ([`SapiConfig`]) and INI directive validation.
pub mod config;
mod executor;
pub(crate) mod ffi;
/// Registering native Rust functions, PHP classes, and startup hooks callable from PHP.
pub mod native;
pub(crate) mod native_functions;
mod process_title;
pub(crate) mod response;
pub(crate) mod server_context;
pub(crate) mod server_vars;

pub use compile_transform::{CompileTransform, Compiled};
pub use config::{IniDirectiveError, SapiConfig, validate_ini_directive};
pub use executor::{ExecutionError, Executor};
pub use process_title::capture_process_title;
pub use response::{BufferedResponseSink, StreamingResponseSink};
pub(crate) use server_context::RequestCStrings;
#[doc(hidden)]
pub use server_vars::php_path;
pub(crate) use server_vars::{ServerVars, ServerVarsCString, path_bytes};

use crate::execution::{
    ExecutionContext, ExecutionHooks, ExecutionOptions, ExecutionReport,
    ExecutionResult, ResponseSink, SinkResult,
};
use config::ResolvedConfig;

/// The engine's startup outcome; mirrors PHP's one engine per process.
static PHP_INIT_RESULT: OnceLock<Result<(), SapiError>> = OnceLock::new();
/// The configuration the engine starts with; mirrors PHP's one engine per process.
static SAPI_CONFIG: OnceLock<SapiConfig> = OnceLock::new();
/// The configuration MINIT and the SAPI callbacks read; mirrors PHP's one engine per
/// process.
pub(crate) static RESOLVED_CONFIG: OnceLock<ResolvedConfig> = OnceLock::new();

/// Latched by [`Engine::shutdown`]; the engine never restarts in-process.
/// It mirrors the engine, which shuts down once per process.
static ENGINE_SHUT_DOWN: AtomicBool = AtomicBool::new(false);
/// Latched when a request's startup fails: PHP may have published request state
/// it never finished initializing, so no later request may run in this process.
/// It mirrors the engine, which cannot be cleaned in place.
static ENGINE_RETIRED: AtomicBool = AtomicBool::new(false);
/// Set when the first initialization begins, before `php_module_startup`.
/// `PHP_INIT_RESULT` is written only once startup returns, so this is what
/// closes the startup-only seams to a call made while modules start, such as
/// one from a host startup hook.
/// It mirrors the engine, which starts once per process.
static ENGINE_STARTUP_BEGUN: AtomicBool = AtomicBool::new(false);

struct StartupEnvironmentMask {
    phprc: Option<OsString>,
    scan_dir: Option<OsString>,
}

impl StartupEnvironmentMask {
    unsafe fn new() -> Self {
        let phprc = std::env::var_os("PHPRC");
        let scan_dir = std::env::var_os("PHP_INI_SCAN_DIR");

        Self::restore("PHPRC", None);
        Self::restore("PHP_INI_SCAN_DIR", None);

        Self { phprc, scan_dir }
    }

    fn restore(name: &str, value: Option<&OsString>) {
        // SAFETY: Construction requires exclusive environment access, which
        // remains in force until this guard is dropped.
        unsafe {
            if let Some(value) = value {
                std::env::set_var(name, value);
            } else {
                std::env::remove_var(name);
            }
        }
        // PHP's `getenv` reads the C runtime's copy, which `std::env` leaves.
        #[cfg(windows)]
        Self::restore_crt(name, value);
    }

    #[cfg(windows)]
    fn restore_crt(name: &str, value: Option<&OsString>) {
        use std::os::windows::ffi::OsStrExt;

        let wide = |text: &std::ffi::OsStr| {
            text.encode_wide()
                .chain([0])
                .collect::<Vec<u16>>()
        };
        let name = wide(name.as_ref());
        let value = value.map(|value| wide(value));

        // SAFETY: both buffers are nul-terminated UTF-16 that outlive the
        // call, and the caller holds exclusive environment access.
        unsafe {
            ffi::ripht_sapi_crt_setenv(
                name.as_ptr(),
                value
                    .as_ref()
                    .map_or(std::ptr::null(), |value| value.as_ptr()),
            );
        }
    }
}

impl Drop for StartupEnvironmentMask {
    fn drop(&mut self) {
        Self::restore("PHPRC", self.phprc.as_ref());
        Self::restore("PHP_INI_SCAN_DIR", self.scan_dir.as_ref());
    }
}

/// Which thread, if any, is inside the engine right now.
///
/// The non-ZTS engine keeps request state in process globals, so two threads
/// executing engine code at once corrupts it. Successive executions may use
/// different threads; within one, every entry comes from the thread that
/// started it, including the callbacks PHP makes while its script runs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Occupancy {
    /// No execution in flight. Any thread may claim it: non-ZTS globals are
    /// process-wide, and each request refreshes the stack bounds PHP checks.
    Idle,
    /// A thread is running engine code. `depth` counts same-thread re-entry;
    /// any other thread is refused, because that is provable concurrency.
    InRipht { carrier: ThreadId, depth: u32 },
    /// Control has been handed to PHP on `carrier`, and Ripht is touching
    /// nothing. Only a callback on `carrier` may enter.
    InPhp { carrier: ThreadId },
}

/// Which caller is inside the engine; mirrors PHP's one non-ZTS engine per process.
static OCCUPANCY: Mutex<Occupancy> = Mutex::new(Occupancy::Idle);

/// What the tracer's pattern table holds between requests, kept because the C
/// table has no read-back and a request's own selection must put it back.
struct TraceTable {
    patterns: Option<crate::TracePatterns>,
    enabled: bool,
    /// A request carrying its own selection is running; direct settings wait
    /// for it to end.
    scoped: bool,
}

impl TraceTable {
    const EMPTY: Self = Self {
        patterns: None,
        enabled: false,
        scoped: false,
    };
}

/// The tracer's pattern table between requests; mirrors the C table PHP's one engine keeps.
static TRACE_TABLE: Mutex<TraceTable> = Mutex::new(TraceTable::EMPTY);

fn trace_table() -> std::sync::MutexGuard<'static, TraceTable> {
    TRACE_TABLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Replaces the tracer's pattern table. On `Err` the table is left empty, so a
/// partial selection never takes effect.
///
/// # Safety
///
/// The caller holds the engine for this thread.
unsafe fn write_trace_table(
    patterns: &crate::TracePatterns,
) -> Result<(), crate::TraceError> {
    let validation = patterns.validate();
    // SAFETY: the caller holds the engine.
    unsafe { ffi::ripht_tracer_clear_patterns() };
    validation?;
    // SAFETY: as above.
    unsafe {
        ffi::ripht_tracer_set_capture_types(c_int::from(
            patterns.captures_types(),
        ));
    }

    // SAFETY: each `CString` outlives its call; the shim parses into its own
    // storage and retains no pointer.
    unsafe {
        for (kind, list) in [(0, patterns.includes()), (1, patterns.excludes())]
        {
            for pattern in list {
                let Ok(text) = CString::new(pattern.as_str()) else {
                    ffi::ripht_tracer_clear_patterns();
                    return Err(crate::TraceError::InvalidPattern(
                        pattern.clone(),
                    ));
                };
                match ffi::ripht_tracer_add_pattern(kind, text.as_ptr()) {
                    ffi::RIPHT_TRACE_PATTERN_ADDED => {}
                    ffi::RIPHT_TRACE_PATTERN_FULL => {
                        ffi::ripht_tracer_clear_patterns();
                        return Err(crate::TraceError::TooManyPatterns {
                            max: crate::MAX_TRACE_PATTERNS,
                        });
                    }
                    // Malformed, or an outcome the two sides disagree about —
                    // the same failure to the caller either way.
                    _ => {
                        ffi::ripht_tracer_clear_patterns();
                        return Err(crate::TraceError::InvalidPattern(
                            pattern.clone(),
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

/// One request's own trace selection
/// ([`ExecutionContext::trace_patterns`](crate::ExecutionContext::trace_patterns)).
///
/// Created under the request's engine entry and before its request guard, so
/// it drops after request teardown and before the entry is released, putting
/// the engine's selection and armed state back.
pub(crate) struct TraceScope {
    applied: bool,
}

impl TraceScope {
    /// Applies `patterns` for the request about to run. `None` changes nothing.
    ///
    /// # Safety
    ///
    /// The caller holds the engine for this thread until the scope drops.
    pub(crate) unsafe fn apply(
        patterns: Option<crate::TracePatterns>,
    ) -> Result<Self, ExecutionError> {
        let Some(patterns) = patterns else {
            return Ok(Self { applied: false });
        };
        if !Engine::trace_capability() {
            return Err(ExecutionError::Trace(
                crate::TraceError::NotRegistered,
            ));
        }
        patterns
            .validate()
            .map_err(ExecutionError::Trace)?;
        // SAFETY: the caller holds the engine.
        if let Err(error) = unsafe { write_trace_table(&patterns) } {
            Self::restore();
            return Err(ExecutionError::Trace(error));
        }
        // SAFETY: as above.
        unsafe { ffi::ripht_tracer_set_enabled(1) };
        trace_table().scoped = true;
        Ok(Self { applied: true })
    }

    /// Whether this request brought its own selection.
    pub(crate) fn is_applied(&self) -> bool {
        self.applied
    }

    fn restore() {
        let mut table = trace_table();
        table.scoped = false;
        // SAFETY: only reached while the scope's request holds the engine. The
        // recorded patterns were accepted when they were set.
        unsafe {
            match &table.patterns {
                Some(patterns) => {
                    let _ = write_trace_table(patterns);
                }
                None => ffi::ripht_tracer_clear_patterns(),
            }
            ffi::ripht_tracer_set_enabled(c_int::from(table.enabled));
        }
    }
}

impl Drop for TraceScope {
    fn drop(&mut self) {
        if self.applied {
            Self::restore();
        }
    }
}

#[cfg(test)]
pub(crate) static ENGINE_TEST_LOCK: Mutex<()> = Mutex::new(());

fn forget_panic_or_else<T>(
    outcome: std::thread::Result<T>,
    fallback: impl FnOnce() -> T,
) -> T {
    match outcome {
        Ok(value) => value,
        Err(payload) => {
            // A caller can panic with a payload whose destructor also panics.
            // Never drop the caught panic payload after containment,
            // especially while returning through a PHP/C callback frame.
            std::mem::forget(payload);

            fallback()
        }
    }
}

/// Locks [`OCCUPANCY`], ignoring poison.
///
/// A poisoned lock means some thread panicked mid-transition. The state itself
/// is a plain enum that is always readable, and refusing every later entry
/// would turn one panic into a dead engine. `Drop` also runs through here, and
/// `Drop` must not panic — a panic crossing a PHP/C frame is undefined
/// behavior.
fn occupancy() -> std::sync::MutexGuard<'static, Occupancy> {
    OCCUPANCY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn current_thread_holds_engine() -> bool {
    let current = std::thread::current().id();

    matches!(
        *occupancy(),
        Occupancy::InRipht { carrier, .. } if carrier == current
    )
}

/// Holds the engine for one thread until dropped.
///
/// Restores the state the entry displaced, so a native entered from
/// [`Occupancy::InPhp`] returns the engine to `InPhp` rather than to `Idle` and
/// leaves the surrounding execution intact.
#[must_use = "the engine is released as soon as this guard drops"]
pub(crate) struct EngineEntry {
    from_php: bool,
}

impl Drop for EngineEntry {
    fn drop(&mut self) {
        let mut state = occupancy();

        *state = match *state {
            Occupancy::InRipht { carrier, depth } if depth > 1 => {
                Occupancy::InRipht {
                    carrier,
                    depth: depth - 1,
                }
            }
            Occupancy::InRipht { carrier, .. } if self.from_php => {
                Occupancy::InPhp { carrier }
            }
            _ => Occupancy::Idle,
        };
    }
}

/// Which side of the boundary an entry arrives from.
///
/// The distinction is load-bearing. An execution already handed to PHP must
/// refuse a *new* execution — two would run PHP at once — while still
/// admitting the callbacks PHP itself makes on the thread running it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum EntryKind {
    /// Starts or ends a span: `start`, the `execute*` family, `shutdown`.
    Outer,
    /// Arrives from inside PHP: native callbacks and request finalization.
    Inner,
    /// Reads or changes engine settings: INI values and trace selection. It
    /// joins the calling thread's own span, and never another thread's or
    /// running PHP's.
    Setting,
}

/// Claims the engine for the calling thread.
///
/// # Errors
///
/// [`SapiError::WrongThread`] when another thread is inside engine code or
/// runs PHP, and for an [`EntryKind::Outer`] or [`EntryKind::Setting`] entry
/// while PHP runs; [`SapiError::ReentrantCall`] for an [`EntryKind::Outer`]
/// entry made from inside this thread's own span, such as a hook or a native.
pub(crate) fn enter_engine(kind: EntryKind) -> Result<EngineEntry, SapiError> {
    let current = std::thread::current().id();
    let mut state = occupancy();

    match *state {
        Occupancy::InRipht { carrier, .. }
            if carrier == current && kind == EntryKind::Outer =>
        {
            Err(SapiError::ReentrantCall)
        }
        Occupancy::InRipht { carrier, depth } if carrier == current => {
            *state = Occupancy::InRipht {
                carrier,
                depth: depth + 1,
            };
            Ok(EngineEntry { from_php: false })
        }
        Occupancy::InRipht { .. } => Err(SapiError::WrongThread),
        Occupancy::InPhp { carrier }
            if carrier == current && kind == EntryKind::Inner =>
        {
            *state = Occupancy::InRipht { carrier, depth: 1 };
            Ok(EngineEntry { from_php: true })
        }
        Occupancy::InPhp { .. } => Err(SapiError::WrongThread),
        Occupancy::Idle => {
            *state = Occupancy::InRipht {
                carrier: current,
                depth: 1,
            };
            Ok(EngineEntry { from_php: false })
        }
    }
}

/// Claims request-local engine authority for one active PHP native callback.
///
/// The returned guard is owned by [`native::Call`], which ties this inner
/// entry to the higher-ranked callback frame and prevents safe code from
/// acquiring request-local authority without a live PHP invocation, or held
/// for one body of a built-in native's C entry.
fn enter_native_callback() -> Result<EngineEntry, SapiError> {
    Engine::currently_ready()?;
    enter_engine(EntryKind::Inner)
}

/// Marks the span in which Ripht has handed control to PHP.
///
/// Held across `php_execute_script` only. While it lives, a native PHP calls
/// on the same thread may claim the engine; on drop that thread takes the
/// engine back at the depth it had.
#[must_use = "the hand-off ends as soon as this guard drops"]
pub(crate) struct EngineHandoff {
    depth: u32,
}

impl EngineHandoff {
    /// Releases the engine to PHP for the duration of the returned guard.
    pub(crate) fn begin() -> Self {
        let mut state = occupancy();
        let (carrier, depth) = match *state {
            Occupancy::InRipht { carrier, depth } => (carrier, depth),
            // A hand-off outside an entry cannot happen through the crate's own
            // call paths; restoring depth 1 keeps the state machine closed
            // rather than asserting against a case that has no caller.
            _ => (std::thread::current().id(), 1),
        };

        *state = Occupancy::InPhp { carrier };

        Self { depth }
    }
}

impl Drop for EngineHandoff {
    fn drop(&mut self) {
        let mut state = occupancy();

        *state = Occupancy::InRipht {
            carrier: std::thread::current().id(),
            depth: self.depth,
        };
    }
}

/// Whether the first engine initialization has been attempted, which closes
/// every startup-only configuration seam.
fn engine_init_attempted() -> bool {
    ENGINE_STARTUP_BEGUN.load(Ordering::Acquire)
        || PHP_INIT_RESULT
            .get()
            .is_some()
}

/// The first configured native function that PHP registered under another
/// handler, or `None` when nothing in the table was displaced.
///
/// `zend_register_functions` stops at the first name already present in the
/// function table and unregisters every function it had added, so the first
/// entry whose name resolves to a foreign handler is the one PHP tripped on.
/// An entry that resolves to nothing is skipped: `disable_functions` removes
/// functions after registration, and a host may disable its own on purpose.
/// The limit of that rule: when `disable_functions` also removes the built-in
/// that caused the collision, every native is absent and nothing is reported.
///
/// # Safety
///
/// PHP module startup must have completed and the caller must hold an engine
/// entry, so that `CG(function_table)` is live and not being mutated.
unsafe fn foreign_native_function(
    table: &[ffi::zend_function_entry],
) -> Option<&CStr> {
    for entry in table
        .iter()
        .take_while(|entry| !entry.fname.is_null())
    {
        // SAFETY: table entries are built from process-lifetime
        // nul-terminated names (see `SapiConfig::resolve`), and the loop stops
        // at the first null name.
        let name = unsafe { CStr::from_ptr(entry.fname) };

        // SAFETY: the pointer is valid for the given length, and the caller
        // guarantees the engine state the lookup reads.
        let registered = unsafe {
            ffi::ripht_sapi_function_handler(
                name.as_ptr(),
                name.to_bytes().len(),
            )
        };

        match (registered, entry.handler) {
            (None, _) => {}
            (Some(found), Some(own)) if std::ptr::fn_addr_eq(found, own) => {}
            _ => return Some(name),
        }
    }

    None
}

/// The first directive in `entries` (the startup INI text) whose value PHP
/// can't read, or `None` if PHP read every entry.
///
/// # Safety
///
/// As for [`foreign_native_function`].
unsafe fn unreadable_ini_directive(entries: &[u8]) -> Option<String> {
    entries
        .split(|byte| matches!(byte, b'\n' | b'\0'))
        .filter(|line| !line.is_empty())
        .find(|line| {
            // SAFETY: the pointer is valid for the given length, and the
            // caller guarantees a started engine no other thread uses.
            unsafe {
                !ffi::ripht_sapi_reads_ini_entry(
                    line.as_ptr().cast(),
                    line.len(),
                )
            }
        })
        .and_then(|line| {
            line.split(|byte| *byte == b'=')
                .next()
        })
        .map(|directive| String::from_utf8_lossy(directive).into_owned())
}

/// Errors returned when configuring, starting, or tuning the PHP engine.
#[derive(Debug, Clone, Error)]
#[non_exhaustive]
pub enum SapiError {
    /// A runtime-only call (such as [`Engine::set_ini`] or
    /// [`Engine::set_trace_patterns`]) ran before [`Engine::start`].
    #[error("PHP engine not initialized")]
    NotInitialized,

    /// PHP module startup failed; the string names the stage that failed.
    #[error("PHP initialization failed: {0}")]
    InitializationFailed(String),

    /// [`Engine::configure`] was called after PHP initialization was already
    /// attempted (whether startup succeeded or failed).
    #[error(
        "PHP initialization was already attempted — configure() must be called before start(), executor(), or execution"
    )]
    AlreadyInitialized,

    /// [`Engine::configure`] was called more than once.
    #[error("SAPI already configured — configure() can only be called once")]
    AlreadyConfigured,

    /// Configured [`SapiConfig::sapi_name`] contains a NUL byte.
    #[error("SAPI name contains null byte: {0:?}")]
    InvalidSapiName(String),

    /// Configured [`SapiConfig::pretty_name`] contains a NUL byte.
    #[error("pretty name contains null byte: {0:?}")]
    InvalidPrettyName(String),

    /// Configured [`SapiConfig::server_software`] contains a NUL byte.
    #[error("server software string contains null byte: {0:?}")]
    InvalidServerSoftware(String),

    /// An INI directive key contains a NUL byte.
    #[error("INI key contains null byte")]
    InvalidIniKey,

    /// An INI directive value contains a NUL byte.
    #[error("INI value contains null byte")]
    InvalidIniValue,

    /// A startup INI directive failed syntax validation
    /// ([`validate_ini_directive`]).
    #[error(transparent)]
    InvalidIniDirective(#[from] IniDirectiveError),

    /// PHP can't read the value of the named startup INI directive
    /// ([`SapiConfig::ini_entries`]) as `php.ini` text, and would start without
    /// the entries after it.
    #[error(
        "PHP can't read the value of the INI directive {0:?}: put a value with \
         characters such as ~, ( or & in quotes, as in php.ini"
    )]
    UnreadableIniDirective(String),

    /// Configured [`SapiConfig::ini_path`] contains a NUL byte.
    #[error("INI path contains null byte")]
    InvalidIniPath,

    /// Configured [`SapiConfig::executable_location`] contains a NUL byte.
    #[error("executable location contains null byte")]
    InvalidExecutableLocation,

    /// Configured [`SapiConfig::automatic_trace_node_limit`] exceeds
    /// [`MAX_TRACE_NODES`](crate::MAX_TRACE_NODES).
    #[error(
        "automatic trace node limit {requested} exceeds the engine maximum {maximum}"
    )]
    AutomaticTraceNodeLimitExceedsMaximum {
        /// Requested per-session node limit.
        requested: u32,
        /// Maximum limit supported by the compiled tracer.
        maximum: u32,
    },

    /// A registered native function shares a name (ASCII case-insensitively)
    /// with another native function, Ripht's built-in
    /// `fastcgi_finish_request`, or an existing PHP / extension function.
    ///
    /// PHP registers a function table all-or-nothing, so a collision would
    /// silently unregister every native function in the table; Ripht rejects
    /// it instead.
    #[error(
        "native function {name:?} shares a name with another PHP function; \
         PHP registers additional native functions all or none"
    )]
    NativeFunctionCollision {
        /// The colliding function name as configured.
        name: String,
    },

    /// A native function has an invalid PHP name (see
    /// [`native::php_name_problem`]) or an [`native::OwnedFunction`] was built
    /// with invalid arginfo.
    #[error("native function {name:?} is invalid: {reason}")]
    InvalidNativeFunction {
        /// The function name, lossily decoded.
        name: String,
        /// Explanation of why the function was rejected.
        reason: &'static str,
    },

    /// PHP had no free reserved function slot (`zend_get_resource_handle`) for
    /// native Rust functions or methods.
    ///
    /// PHP provides a fixed pool of reserved slots per process shared with
    /// Zend extensions. Startup fails and shuts PHP down rather than leaving
    /// native functions unbound.
    #[error(
        "no reserved function slot is free for native functions: \
         zend_get_resource_handle() returned -1"
    )]
    NativeSlotUnavailable,

    /// A native class passed to [`native::configure_classes`] or
    /// [`native::OwnedClass`] is malformed (invalid name, duplicate method, or
    /// missing table terminator).
    #[error("native class {name:?} is invalid: {reason}")]
    InvalidNativeClass {
        /// The class name as configured.
        name: String,
        /// Explanation of why the class was rejected.
        reason: &'static str,
    },

    /// A configured native class shares a name (ASCII case-insensitively) with
    /// a class PHP or an extension already declared.
    #[error(
        "native class {name:?} shares a name with a class PHP already declares"
    )]
    NativeClassCollision {
        /// The colliding class name as configured.
        name: String,
    },

    /// PHP rejected an INI change in [`Engine::set_ini`] (unknown directive or
    /// not modifiable at runtime).
    #[error("Failed to set INI: {0}")]
    IniSetFailed(String),

    /// Linked PHP symbols were not available (build-contract violation).
    #[error(
        "PHP engine symbols unavailable. The crate statically links a PHP prefix at build \
         time (RIPHT_PHP_SAPI_PREFIX, containing lib/libphp.a, include/php/, and the \
         target-required link-plan source); see README \"Getting a PHP prefix\""
    )]
    LibraryNotFound,

    /// [`Engine::shutdown`] already ran; non-ZTS PHP cannot restart in the
    /// same process.
    #[error(
        "PHP engine has been shut down; the non-ZTS engine cannot restart in this process"
    )]
    ShutDown,

    /// An earlier request failed during `php_request_startup`, retiring the
    /// engine for this process. Start a new process to continue running PHP.
    #[error(
        "PHP engine is retired: a request's startup failed in this process, so no further \
         request may run; start a new process"
    )]
    EngineRetired,

    /// A new execution or startup call was made from inside an active engine
    /// call on the same thread (such as a request hook, native function, or
    /// startup hook). Non-ZTS PHP cannot nest requests.
    #[error(
        "engine call made from inside an engine call on this thread (a hook, native, or \
         startup hook); the non-ZTS engine cannot nest requests"
    )]
    ReentrantCall,

    /// Another thread is currently using PHP, or a call arrived while PHP was
    /// executing a script.
    ///
    /// Non-ZTS PHP runs one request at a time in a process; successive
    /// requests may use different threads, and callbacks during a request must
    /// stay on the thread running PHP.
    #[error(
        "PHP call attempted while another thread is inside the engine or running PHP. This \
         non-ZTS build keeps request state in process globals, so engine calls must not \
         overlap, and PHP's callbacks must arrive on the thread running it"
    )]
    WrongThread,
}

/// Entry point for configuring, starting, executing scripts on, and shutting
/// down the process-global PHP engine.
///
/// Because non-ZTS PHP has one engine per process, `Engine` exposes associated
/// functions rather than an owned instance. Only one caller can use PHP at a
/// time (see the crate docs on
/// [one request at a time](crate#one-request-at-a-time)). For help picking
/// between buffered, streaming, hook, sink, and CLI execution, see
/// [choosing an execute method](crate#choosing-an-execute-method).
///
/// # Startup and configuration order
///
/// - Call [`Engine::configure`] **before** the first [`start`](Self::start),
///   [`executor`](Self::executor), or `execute*` call.
/// - Execution methods ([`execute`](Self::execute), [`execute_streaming`](Self::execute_streaming),
///   [`execute_with_sink`](Self::execute_with_sink), [`executor`](Self::executor),
///   and siblings) start PHP automatically on first use.
/// - Runtime tuning methods ([`set_ini`](Self::set_ini), [`get_ini`](Self::get_ini),
///   [`set_trace_patterns`](Self::set_trace_patterns),
///   [`clear_trace_patterns`](Self::clear_trace_patterns), and
///   [`set_trace_enabled`](Self::set_trace_enabled)) do **not** start PHP on
///   demand — call `Engine::start()?` first, or they return
///   [`SapiError::NotInitialized`] (`None` for `get_ini`).
pub struct Engine {
    _marker: std::marker::PhantomData<*mut ()>,
}

impl Engine {
    /// Applies startup [`SapiConfig`] before PHP initializes.
    ///
    /// Call once from a single thread during process startup before any
    /// [`start`](Self::start), [`executor`](Self::executor), or `execute*`
    /// call. `configure` isn't synchronized against them: configuration racing
    /// an initialization path may be ignored without an error.
    ///
    /// # Errors
    ///
    /// Returns [`SapiError::AlreadyInitialized`] if PHP initialization was
    /// already attempted (whether it succeeded or failed), or
    /// [`SapiError::AlreadyConfigured`] if `configure` was already called.
    pub fn configure(config: SapiConfig) -> Result<(), SapiError> {
        if PHP_INIT_RESULT
            .get()
            .is_some()
        {
            return Err(SapiError::AlreadyInitialized);
        }
        SAPI_CONFIG
            .set(config)
            .map_err(|_| SapiError::AlreadyConfigured)
    }

    pub(crate) fn configure_with_native_functions(
        config: SapiConfig,
        functions: &'static [native::Function],
    ) -> Result<(), SapiError> {
        Self::configure(config.with_native_functions(functions))
    }

    /// Starts the process-global PHP engine if it is not already running.
    ///
    /// Safe to call repeatedly once healthy (subsequent calls return `Ok(())`).
    /// Call [`Engine::configure`] beforehand if you need custom startup
    /// settings. Ordinary script execution starts the engine automatically,
    /// so calling `start()` explicitly is needed only when you want to verify
    /// PHP startup up front or call [`set_ini`](Self::set_ini) /
    /// [`set_trace_patterns`](Self::set_trace_patterns) before the first
    /// request.
    ///
    /// # Errors
    ///
    /// Returns [`SapiError::ShutDown`] after [`Engine::shutdown`],
    /// [`SapiError::EngineRetired`] after a failed request startup,
    /// [`SapiError::WrongThread`] while another thread is using the engine,
    /// [`SapiError::ReentrantCall`] if called from a startup hook, or the
    /// startup failure (such as [`SapiError::NativeFunctionCollision`] or
    /// [`SapiError::InitializationFailed`]).
    pub fn start() -> Result<(), SapiError> {
        Self::init(false)
    }

    /// Starts the PHP engine while temporarily hiding `PHPRC` and
    /// `PHP_INI_SCAN_DIR` from the process environment so host environment
    /// variables cannot inject unexpected `.ini` files.
    ///
    /// An explicit [`SapiConfig::ini_path`] still applies. Both environment
    /// variables are restored when the first initialization attempt finishes
    /// (even on error or unwind). Later calls do not modify the environment.
    ///
    /// # Safety
    ///
    /// The caller must guarantee that no other thread reads or writes process
    /// environment variables during the first initialization attempt. PHP
    /// startup can terminate the process on an unguarded Zend bailout; this
    /// function does not change that PHP behavior.
    pub unsafe fn start_with_isolated_ini() -> Result<(), SapiError> {
        Self::init(true)
    }

    fn init(isolate_ini: bool) -> Result<(), SapiError> {
        if ENGINE_SHUT_DOWN.load(Ordering::Acquire) {
            return Err(SapiError::ShutDown);
        }
        if ENGINE_RETIRED.load(Ordering::Acquire) {
            return Err(SapiError::EngineRetired);
        }

        let _entry = match enter_engine(EntryKind::Outer) {
            Err(SapiError::ReentrantCall)
                if PHP_INIT_RESULT
                    .get()
                    .is_some_and(Result::is_ok) =>
            {
                return Ok(());
            }
            entry => entry?,
        };

        let init_result = PHP_INIT_RESULT.get_or_init(|| {
            ENGINE_STARTUP_BEGUN.store(true, Ordering::Release);

            #[cfg(feature = "tracing")]
            info!("Initializing Engine");

            let config = SAPI_CONFIG
                .get()
                .cloned()
                .unwrap_or_default();
            let resolved = config.resolve()?;
            let resolved = RESOLVED_CONFIG.get_or_init(|| resolved);

            let _environment_mask = if isolate_ini {
                // SAFETY: The unsafe caller guarantees exclusive process
                // environment access until this initialization returns.
                Some(unsafe { StartupEnvironmentMask::new() })
            } else {
                None
            };

            // SAFETY: One-time PHP engine initialization via OnceLock.
            // All pointers/callbacks are static or 'static and remain valid.
            // ResolvedConfig fields are Box::leak'd to 'static.
            unsafe {
                ffi::sapi_module.name = resolved.sapi_name.as_ptr() as *mut _;
                ffi::sapi_module.pretty_name =
                    resolved.pretty_name.as_ptr() as *mut _;

                // Register callbacks
                ffi::sapi_module.startup = Some(callbacks::ripht_sapi_startup);
                ffi::sapi_module.shutdown =
                    Some(callbacks::ripht_sapi_shutdown);
                ffi::sapi_module.activate =
                    Some(callbacks::ripht_sapi_activate);
                ffi::sapi_module.deactivate =
                    Some(callbacks::ripht_sapi_deactivate);

                ffi::sapi_module.ub_write = Some(ffi::ripht_sapi_ub_write_entry);
                ffi::sapi_module.flush = Some(ffi::ripht_sapi_flush_entry);
                ffi::sapi_module.sapi_error = Some(ffi::ripht_sapi_error_shim);
                ffi::sapi_module.ini_defaults =
                    Some(ffi::ripht_sapi_ini_defaults);

                ffi::sapi_module.header_handler =
                    Some(callbacks::ripht_sapi_header_handler);

                ffi::sapi_module.send_headers =
                    Some(ffi::ripht_sapi_send_headers_entry);
                ffi::sapi_module.send_header =
                    Some(callbacks::ripht_sapi_send_header);

                ffi::sapi_module.read_post =
                    Some(callbacks::ripht_sapi_read_post);
                ffi::sapi_module.read_cookies =
                    Some(callbacks::ripht_sapi_read_cookies);

                ffi::sapi_module.register_server_variables =
                    Some(ffi::ripht_sapi_register_server_variables_entry);

                ffi::sapi_module.log_message =
                    Some(callbacks::ripht_sapi_log_message);
                ffi::sapi_module.get_request_time =
                    Some(callbacks::ripht_sapi_get_request_time);
                ffi::sapi_module.getenv = Some(callbacks::ripht_sapi_getenv);

                ffi::sapi_module.php_ini_ignore =
                    i32::from(resolved.ignore_php_ini);
                ffi::sapi_module.php_ini_ignore_cwd =
                    i32::from(resolved.ignore_cwd_ini);
                ffi::sapi_module.phpinfo_as_text =
                    i32::from(resolved.phpinfo_as_text);

                if let Some(ini_path) = resolved.ini_path {
                    ffi::sapi_module.php_ini_path_override =
                        ini_path.as_ptr() as *mut _;
                }

                if let Some(executable_location) = resolved.executable_location
                {
                    ffi::sapi_module.executable_location =
                        executable_location.as_ptr() as *mut _;
                    // `executable_location` is leaked for the process.
                    ffi::ripht_sapi_set_php_binary(executable_location.as_ptr());
                }

                ffi::sapi_module.additional_functions = resolved
                    .native_functions
                    .as_ptr();

                #[cfg(feature = "tracing")]
                trace!("Starting SAPI");

                ffi::ripht_sapi_signal_startup();
                ffi::sapi_startup(&mut ffi::sapi_module);

                // sapi_startup() nulls `ini_entries` as its first statement,
                // so the blob must be assigned afterwards — the same order
                // php_embed.c uses. Entries are parsed at the end of
                // php_init_config() during module startup, overriding any
                // discovered php.ini.
                ffi::sapi_module.ini_entries =
                    resolved.ini_entries.as_ptr() as *const _;

                // MINIT runs inside `php_module_startup` below, so the tracer's
                // capability has to be visible to C before that line and cannot
                // be revisited after it. Declining to register is the only true
                // zero; what is traced within a registered engine stays
                // changeable at runtime.
                ffi::ripht_tracer_set_capability(c_int::from(
                    resolved.function_tracing,
                ));

                // The reserved function slot is taken in MINIT too, and only
                // when raw or owned natives need it.
                ffi::ripht_native_slot_request(c_int::from(
                    resolved.wants_native_slot(),
                ));

                #[cfg(feature = "tracing")]
                trace!("Initializing SAPI module");

                // Ripht registers its own module. MINIT runs inside this call,
                // and it is the only window in which `zend_observer_fcall_register`
                // is legal — php-src opens observers at `main/main.c:2230` and
                // freezes handle offsets at `:2380`, with module MINITs at `:2354`
                // in between. Registered unconditionally so the seam is exercised
                // by every build and every test run, not only when a caller opts
                // into something that uses it.
                let result = ffi::php_module_startup(
                    &mut ffi::sapi_module,
                    ffi::ripht_sapi_module_entry(),
                );

                if result == ffi::FAILURE {
                    #[cfg(feature = "tracing")]
                    error!("SAPI module startup failed");

                    ffi::sapi_shutdown();

                    Err(SapiError::InitializationFailed(
                        "SAPI module initialization failed".to_string(),
                    ))
                } else if !resolved.ignore_ini_errors
                    && let Some(directive) =
                        // SAFETY: module startup succeeded, and `_entry` holds
                        // the engine for this whole initialization.
                        unreadable_ini_directive(resolved.ini_entries)
                {
                    // PHP ignores the syntax error and starts without the
                    // entries after it, `disable_functions` or Ripht's own
                    // `session.upload_progress.enabled=0` among them.
                    ffi::php_module_shutdown();
                    ffi::sapi_shutdown();

                    Err(SapiError::UnreadableIniDirective(directive))
                } else if !resolved.ignore_ini_errors
                    && !resolved.session_upload_progress
                    && ffi::ripht_sapi_session_upload_progress_enabled()
                {
                    ffi::php_module_shutdown();
                    ffi::sapi_shutdown();

                    Err(SapiError::InitializationFailed(
                        "session.upload_progress.enabled is on after startup \
                         (CVE-2026-115560)"
                            .to_string(),
                    ))
                } else if ffi::ripht_sapi_minit_calls() != 1 {
                    // A module can be rejected without `php_module_startup`
                    // failing — a duplicate name is the documented case — and the
                    // symptom is simply that nothing registered from MINIT ever
                    // works, forever, silently. One comparison at boot turns that
                    // into a typed error.
                    //
                    // Unlike the branch above, module startup *succeeded* here:
                    // MINIT has run and module globals, opcache and the interned
                    // string table are live. Tearing down with `sapi_shutdown`
                    // alone would strand all of it and skip MSHUTDOWN, which is
                    // where module-owned allocations are released.
                    ffi::php_module_shutdown();
                    ffi::sapi_shutdown();

                    Err(SapiError::InitializationFailed(format!(
                        "module MINIT ran {} times, expected exactly 1",
                        ffi::ripht_sapi_minit_calls()
                    )))
                } else if resolved.function_tracing
                    && ffi::ripht_tracer_registered() == 0
                {
                    // Requested but not registered. Without this the engine
                    // would run happily and trace nothing, forever, with no
                    // symptom to notice.
                    ffi::php_module_shutdown();
                    ffi::sapi_shutdown();

                    Err(SapiError::InitializationFailed(
                        "function tracing was requested but the observer did not register"
                            .to_string(),
                    ))
                } else if let Some(name) =
                    // SAFETY: `php_module_startup` returned success above and
                    // `_entry` holds the outer engine entry for this whole
                    // initialization, so `CG(function_table)` is live and no
                    // other thread mutates it.
                    foreign_native_function(resolved.native_functions)
                {
                    // `php_module_startup` discards the FAILURE that
                    // `zend_register_functions` returns for a taken name, after
                    // unregistering every function it had added from the same
                    // table. Ripht's own `fastcgi_finish_request` goes with
                    // them, and the only trace is an E_CORE_WARNING.
                    //
                    // Module startup succeeded, so teardown mirrors the arms
                    // above: MSHUTDOWN has to run.
                    ffi::php_module_shutdown();
                    ffi::sapi_shutdown();

                    Err(SapiError::NativeFunctionCollision {
                        name: name
                            .to_string_lossy()
                            .into_owned(),
                    })
                } else if let Some(name) = native::refused_class() {
                    // MINIT stops registering at the first class whose name
                    // is taken rather than let `zend_register_internal_class_ex`
                    // overwrite the existing class-table entry. Module startup
                    // succeeded, so teardown runs MSHUTDOWN as above.
                    ffi::php_module_shutdown();
                    ffi::sapi_shutdown();

                    Err(SapiError::NativeClassCollision { name })
                } else if let Err(error) =
                    // SAFETY: module startup returned. The slots were bound
                    // inside it, from the post-startup callback MINIT chained.
                    native::require_native_slot(resolved.wants_native_slot())
                {
                    // Module startup succeeded, so teardown runs MSHUTDOWN as
                    // above.
                    ffi::php_module_shutdown();
                    ffi::sapi_shutdown();

                    Err(error)
                } else {
                    // After startup, so opcache's preload request, which runs
                    // inside it, sees no `PHP_CLI_PROCESS_TITLE`, as in php-cli.
                    ffi::ripht_cli_request_constants(c_int::from(
                        resolved.cli_functions,
                    ));
                    // After startup, as php-cli's `main` sets it.
                    if resolved.extended_info {
                        ffi::ripht_sapi_extended_info();
                    }
                    #[cfg(feature = "tracing")]
                    info!("SAPI module initialized");
                    Ok(())
                }
            }
        });

        match init_result {
            Ok(()) => Ok(()),
            // Clone the original error instead of wrapping it redundantly.
            // The error already contains descriptive context.
            Err(e) => Err(e.clone()),
        }
    }

    /// Permanently shuts down the PHP engine for this process.
    ///
    /// Safe to call more than once; does nothing if the engine never started,
    /// failed to start, is busy on another thread, or is called from inside a
    /// hook or native callback. Once shut down, [`Engine::is_initialized`]
    /// returns `false` and further [`Engine::start`] or `execute*` calls fail
    /// with [`SapiError::ShutDown`] / [`ExecutionError::ShutDown`] because
    /// non-ZTS PHP cannot restart in-process.
    pub fn shutdown() {
        if PHP_INIT_RESULT
            .get()
            .map(Result::is_ok)
            != Some(true)
        {
            return;
        }

        let Ok(_entry) = enter_engine(EntryKind::Outer) else {
            return;
        };

        if ENGINE_SHUT_DOWN.swap(true, Ordering::AcqRel) {
            return;
        }

        // SAFETY: Runs at most once under an exclusive engine entry after a
        // successful module init; the latch above is set first, so no
        // execution path can re-enter the engine once these begin.
        unsafe {
            ffi::php_module_shutdown();
            ffi::sapi_shutdown();
        }
    }

    /// Changes a PHP INI setting on an already-started engine.
    ///
    /// Requires a prior [`start`](Self::start); does not start PHP on demand.
    /// Because PHP may restore modified INI entries when a later request shuts
    /// down, prefer [`ExecutionContext::ini`] for per-request overrides or
    /// [`SapiConfig::ini_entry`] for permanent startup overrides.
    ///
    /// PHP can warn about the value. Inside a native, the script's error handler
    /// for that warning can't switch fibers: `Fiber::start()`, `suspend()`,
    /// `resume()` and `throw()` there throw `FiberError`.
    ///
    /// # Errors
    ///
    /// Returns [`SapiError::NotInitialized`] before [`start`](Self::start),
    /// [`SapiError::WrongThread`] while a script runs or another thread holds
    /// the engine, [`SapiError::InvalidIniKey`] or [`SapiError::InvalidIniValue`]
    /// for embedded NUL bytes, or [`SapiError::IniSetFailed`] if PHP rejects
    /// the directive or a fatal error ends the script's error handler.
    pub fn set_ini(
        key: impl Into<Vec<u8>>,
        value: impl Into<Vec<u8>>,
    ) -> Result<(), SapiError> {
        // As an associated function this can be reached before the engine is
        // up; the Zend INI calls below would dereference an uninitialized
        // engine. Refuse a dead engine instead, and a running script.
        let _entry = Self::enter_settings()?;

        let k_str = key.into();
        let v_str = value.into();

        let key_cstr = CString::new(k_str.clone())
            .map_err(|_| SapiError::InvalidIniKey)?;
        let value_cstr = CString::new(v_str.clone())
            .map_err(|_| SapiError::InvalidIniValue)?;

        // SAFETY: `_entry` holds the started engine, and both strings outlive
        // the calls that read them.
        unsafe {
            let name = ffi::ripht_sapi_string_init_interned(
                key_cstr.as_ptr(),
                k_str.len(),
                true,
            );

            if name.is_null() {
                return Err(SapiError::IniSetFailed(
                    String::from_utf8(k_str).unwrap_or_default(),
                ));
            }

            let result = ffi::ripht_sapi_change_ini_entry(
                name,
                value_cstr.as_ptr(),
                v_str.len(),
            );

            if result != ffi::SUCCESS {
                return Err(SapiError::IniSetFailed(
                    String::from_utf8(k_str).unwrap_or_default(),
                ));
            }

            Ok(())
        }
    }

    /// Reads a PHP INI setting's current string value.
    ///
    /// Returns `None` if the key does not exist, the engine has not started,
    /// or a PHP script is currently executing.
    pub fn get_ini(key: &str) -> Option<String> {
        // As an associated function this is reachable before the engine is
        // up; a `zend_ini_string` call then would read a dead engine, and
        // during a script it would race the script's own INI changes.
        let _entry = Self::enter_settings().ok()?;

        #[cfg(feature = "tracing")]
        trace!(ini_key = key, "Getting INI value");

        let key_cstr = CString::new(key).ok()?;

        unsafe {
            let ptr = ffi::zend_ini_string(key_cstr.as_ptr(), key.len(), 0);
            if ptr.is_null() {
                None
            } else {
                Some(
                    std::ffi::CStr::from_ptr(ptr)
                        .to_string_lossy()
                        .into_owned(),
                )
            }
        }
    }

    /// Starts the PHP engine if needed and returns a reusable [`Executor`]
    /// handle exposing the same `execute*` methods.
    ///
    /// # Errors
    ///
    /// Returns [`SapiError::ShutDown`] after [`shutdown`](Self::shutdown),
    /// [`SapiError::EngineRetired`] if retired, [`SapiError::WrongThread`] if
    /// another thread occupies the engine, or any initialization error.
    pub fn executor() -> Result<Executor, SapiError> {
        Executor::new()
    }

    /// Executes a PHP script and buffers the entire response into an
    /// [`ExecutionResult`].
    ///
    /// Starts PHP automatically on first use. For large or unbounded responses,
    /// use [`execute_streaming`](Self::execute_streaming) or
    /// [`execute_with_sink`](Self::execute_with_sink) so the body is not held
    /// in memory.
    ///
    /// PHP-level failures (warnings, uncaught exceptions, fatal errors, or
    /// non-zero `exit()`) return `Ok(result)` rather than `Err` — check
    /// [`ExecutionResult::has_errors`] and [`ExecutionResult::exit_status`].
    ///
    /// # Errors
    ///
    /// Returns [`ExecutionError::ScriptNotFound`] or
    /// [`ExecutionError::InvalidPath`] for an invalid script path,
    /// [`ExecutionError::StartupFailed`] if PHP fails to start the request,
    /// [`ExecutionError::IniOverrideFailed`] if a per-request INI override
    /// fails, [`ExecutionError::Initialization`] if engine boot fails, or
    /// [`ExecutionError::ShutDown`] / [`ExecutionError::EngineRetired`] /
    /// [`ExecutionError::WrongThread`] / [`ExecutionError::ReentrantCall`] for
    /// engine-state violations.
    pub fn execute(
        ctx: ExecutionContext,
    ) -> Result<ExecutionResult, ExecutionError> {
        Self::executor()
            .map_err(ExecutionError::from)?
            .execute(ctx)
    }

    /// Executes a PHP CLI command built with [`CliRequest`](crate::CliRequest)
    /// (inline `-r`, stdin, lint `-l`, `-i`, `-m`, `-v`, line loops, and
    /// siblings) and buffers its output.
    ///
    /// PHP syntax or runtime failures return `Ok(result)` with a non-zero
    /// [`ExecutionResult::exit_status`].
    ///
    /// # Errors
    ///
    /// Returns [`ExecutionError`] if the command's source file cannot be
    /// opened, stdin is unavailable, the interactive shell is unavailable, or
    /// the engine cannot start/run the request.
    pub fn execute_cli(
        command: crate::CliCommand,
    ) -> Result<ExecutionResult, ExecutionError> {
        Self::executor()
            .map_err(ExecutionError::from)?
            .execute_cli(command)
    }

    /// Executes a PHP CLI command and invokes `on_output` for each output
    /// chunk as PHP writes it. The returned [`ExecutionResult::body`] is empty.
    ///
    /// # Errors
    ///
    /// Same as [`execute_cli`](Self::execute_cli).
    pub fn execute_cli_streaming<F>(
        command: crate::CliCommand,
        on_output: F,
    ) -> Result<ExecutionResult, ExecutionError>
    where
        F: FnMut(&[u8]) + 'static,
    {
        Self::executor()
            .map_err(ExecutionError::from)?
            .execute_cli_streaming(command, on_output)
    }

    /// Streams a PHP CLI command's output to `on_output`, allowing the
    /// callback to stop delivery by returning [`SinkResult::Closed`] or
    /// [`SinkResult::Abort`].
    ///
    /// Returning `Closed` or `Abort` stops the PHP script with exit status
    /// `255` (matching `php-cli` on a broken stdout pipe), unless the script
    /// called `ignore_user_abort(true)`, in which case it runs to completion
    /// with later output discarded.
    ///
    /// # Errors
    ///
    /// Same as [`execute_cli`](Self::execute_cli).
    pub fn execute_cli_streaming_fallible<F>(
        command: crate::CliCommand,
        on_output: F,
    ) -> Result<ExecutionResult, ExecutionError>
    where
        F: FnMut(&[u8]) -> SinkResult + 'static,
    {
        Self::executor()
            .map_err(ExecutionError::from)?
            .execute_cli_streaming_fallible(command, on_output)
    }

    /// Executes a PHP script and invokes `on_output` with each chunk of output
    /// as PHP writes it.
    ///
    /// The returned [`ExecutionResult`] still contains status, headers,
    /// diagnostics, and any function trace; its [`body`](ExecutionResult::body)
    /// is empty because chunks were delivered to `on_output`.
    ///
    /// # Errors
    ///
    /// Same as [`execute`](Self::execute).
    pub fn execute_streaming<F>(
        ctx: ExecutionContext,
        on_output: F,
    ) -> Result<ExecutionResult, ExecutionError>
    where
        F: FnMut(&[u8]) + 'static,
    {
        Self::executor()
            .map_err(ExecutionError::from)?
            .execute_streaming(ctx, on_output)
    }

    /// Streams script output to `on_output`, allowing the callback to refuse
    /// further chunks by returning [`SinkResult::Closed`] or
    /// [`SinkResult::Abort`].
    ///
    /// For CLI requests, a refused chunk stops the script just like
    /// [`execute_cli_streaming_fallible`](Self::execute_cli_streaming_fallible).
    /// For web requests, PHP keeps running with subsequent output discarded.
    ///
    /// # Errors
    ///
    /// Same as [`execute`](Self::execute).
    pub fn execute_streaming_fallible<F>(
        ctx: ExecutionContext,
        on_output: F,
    ) -> Result<ExecutionResult, ExecutionError>
    where
        F: FnMut(&[u8]) -> SinkResult + 'static,
    {
        Self::executor()
            .map_err(ExecutionError::from)?
            .execute_streaming_fallible(ctx, on_output)
    }

    /// Executes a PHP script with [`ExecutionHooks`] callbacks for request
    /// start, flushes, headers, status, PHP messages, output, and completion.
    ///
    /// Panics in PHP-driven callbacks (`on_flush`) are contained and recorded
    /// in [`ExecutionResult::callback_panics`]; panics in Rust-side hooks tear
    /// down the request cleanly and propagate to the caller.
    ///
    /// # Errors
    ///
    /// Same as [`execute`](Self::execute).
    pub fn execute_with_hooks<H: ExecutionHooks + 'static>(
        ctx: ExecutionContext,
        hooks: H,
    ) -> Result<ExecutionResult, ExecutionError> {
        Self::executor()
            .map_err(ExecutionError::from)?
            .execute_with_hooks(ctx, hooks)
    }

    /// Executes a PHP script and streams status, headers, body chunks,
    /// flushes, and completion/abort events directly into `sink`, returning an
    /// [`ExecutionReport`].
    ///
    /// # Errors
    ///
    /// Same as [`execute`](Self::execute).
    pub fn execute_with_sink<S>(
        ctx: ExecutionContext,
        sink: S,
    ) -> Result<ExecutionReport, ExecutionError>
    where
        S: ResponseSink + 'static,
    {
        Self::executor()
            .map_err(ExecutionError::from)?
            .execute_with_sink(ctx, sink)
    }

    /// Executes a PHP script with a [`ResponseSink`] and per-request
    /// [`ExecutionOptions`] (cooperative deadline, shared
    /// [`ExecutionControl`](crate::ExecutionControl), request-scoped state for
    /// native callbacks, and per-request trace sampling).
    ///
    /// # Errors
    ///
    /// Same as [`execute`](Self::execute), plus
    /// [`ExecutionError::ControlAlreadyUsed`] if `options` reuses an
    /// [`ExecutionControl`](crate::ExecutionControl) that already ran a
    /// request.
    pub fn execute_with_sink_and_options<S>(
        ctx: ExecutionContext,
        sink: S,
        options: ExecutionOptions,
    ) -> Result<ExecutionReport, ExecutionError>
    where
        S: ResponseSink + 'static,
    {
        Self::executor()
            .map_err(ExecutionError::from)?
            .execute_with_sink_and_options(ctx, sink, options)
    }

    /// Returns `true` if the per-function tracer was registered when the
    /// engine booted ([`SapiConfig::function_tracing`]).
    ///
    /// This cannot change after startup because PHP only allows registering
    /// function observers during module MINIT.
    #[must_use]
    pub fn trace_capability() -> bool {
        // SAFETY: reads a C static int; valid before and after boot.
        unsafe { ffi::ripht_tracer_registered() != 0 }
    }

    /// Replaces the engine's active [`TracePatterns`](crate::TracePatterns)
    /// and enables recording for subsequent requests.
    ///
    /// Takes effect on the next request without restarting PHP. Requires
    /// [`start`](Self::start) and [`SapiConfig::function_tracing`] enabled at
    /// startup. If any pattern is rejected, the pattern table is cleared so a
    /// partial filter never runs silently.
    ///
    /// Use [`set_trace_enabled`](Self::set_trace_enabled) to pause tracing
    /// while keeping your patterns, or
    /// [`clear_trace_patterns`](Self::clear_trace_patterns) to clear them.
    /// When called from a hook or native callback during a request that has
    /// its own [`ExecutionContext::trace_patterns`], the new patterns apply
    /// once that request finishes.
    ///
    /// # Errors
    ///
    /// Returns [`TraceError::NotRegistered`](crate::TraceError::NotRegistered)
    /// if tracing was not registered at startup,
    /// [`TraceError::InvalidPattern`](crate::TraceError::InvalidPattern) or
    /// [`TraceError::TooManyPatterns`](crate::TraceError::TooManyPatterns) for
    /// bad patterns, or [`TraceError::Engine`](crate::TraceError::Engine) if
    /// the engine is not started or is busy.
    pub fn set_trace_patterns(
        patterns: &crate::TracePatterns,
    ) -> Result<(), crate::TraceError> {
        let _entry = Self::enter_settings()?;
        if !Self::trace_capability() {
            return Err(crate::TraceError::NotRegistered);
        }

        let mut table = trace_table();
        let written = if table.scoped {
            patterns.validate()
        } else {
            // SAFETY: the settings entry holds the engine for this thread.
            unsafe { write_trace_table(patterns) }
        };
        if let Err(error) = written {
            table.patterns = None;
            return Err(error);
        }
        if !table.scoped {
            // SAFETY: as above.
            unsafe { ffi::ripht_tracer_set_enabled(1) };
        }
        table.patterns = Some(patterns.clone());
        table.enabled = true;
        Ok(())
    }

    /// Clears all active trace patterns and disables recording.
    ///
    /// Requires a started engine with [`SapiConfig::function_tracing`] enabled.
    ///
    /// # Errors
    ///
    /// Returns [`TraceError::NotRegistered`](crate::TraceError::NotRegistered)
    /// or [`TraceError::Engine`](crate::TraceError::Engine).
    pub fn clear_trace_patterns() -> Result<(), crate::TraceError> {
        let _entry = Self::enter_settings()?;
        if !Self::trace_capability() {
            return Err(crate::TraceError::NotRegistered);
        }
        let mut table = trace_table();
        if !table.scoped {
            // SAFETY: as above.
            unsafe {
                ffi::ripht_tracer_clear_patterns();
                ffi::ripht_tracer_set_enabled(0);
            }
        }
        table.patterns = None;
        table.enabled = false;
        Ok(())
    }

    /// Enables or pauses trace recording without discarding patterns set by
    /// [`set_trace_patterns`](Self::set_trace_patterns).
    ///
    /// While paused, PHP skips installing per-function observer handlers.
    /// Requires a started engine with [`SapiConfig::function_tracing`] enabled.
    ///
    /// # Errors
    ///
    /// Returns [`TraceError::NotRegistered`](crate::TraceError::NotRegistered)
    /// or [`TraceError::Engine`](crate::TraceError::Engine).
    pub fn set_trace_enabled(enabled: bool) -> Result<(), crate::TraceError> {
        let _entry = Self::enter_settings()?;
        if !Self::trace_capability() {
            return Err(crate::TraceError::NotRegistered);
        }
        let mut table = trace_table();
        if !table.scoped {
            // SAFETY: as above.
            unsafe { ffi::ripht_tracer_set_enabled(c_int::from(enabled)) };
        }
        table.enabled = enabled;
        Ok(())
    }

    /// Claims the engine for one settings read or change: refused while a
    /// script runs or another thread is inside, joined from this thread's own
    /// span outside script execution (a request hook or a native).
    fn enter_settings() -> Result<EngineEntry, SapiError> {
        Self::currently_ready()?;
        let entry = enter_engine(EntryKind::Setting)?;
        Self::currently_ready()?;
        Ok(entry)
    }

    /// Checks the engine is live, then claims it for this thread.
    ///
    /// The returned guard releases the engine when it drops, restoring the
    /// hand-off state if this entry came from PHP.
    ///
    /// # Errors
    ///
    /// As [`currently_ready`](Self::currently_ready), plus
    /// [`SapiError::WrongThread`] when another thread is already inside or PHP
    /// is running, and [`SapiError::ReentrantCall`] from inside this thread's
    /// own engine call.
    pub(crate) fn enter_engine_scope() -> Result<EngineEntry, SapiError> {
        Self::currently_ready()?;
        let entry = enter_engine(EntryKind::Outer)?;
        // Again under the claim: a request that held the engine while this
        // thread waited may have retired it or shut it down.
        Self::currently_ready()?;
        Ok(entry)
    }

    /// Checks a live engine without invoking lazy initialization.
    ///
    /// Native callbacks use this for request-local operations such as manual
    /// trace sessions. Calling `start` there would be wrong before boot: it
    /// initializes PHP as a side effect instead of reporting that no engine
    /// exists yet.
    pub(crate) fn currently_ready() -> Result<(), SapiError> {
        if PHP_INIT_RESULT
            .get()
            .map(Result::is_ok)
            != Some(true)
        {
            return Err(SapiError::NotInitialized);
        }

        if ENGINE_SHUT_DOWN.load(Ordering::Acquire) {
            return Err(SapiError::ShutDown);
        }

        if ENGINE_RETIRED.load(Ordering::Acquire) {
            return Err(SapiError::EngineRetired);
        }

        Ok(())
    }

    /// Returns `true` if an earlier failed request startup retired the engine
    /// for this process.
    ///
    /// Once retired, every request and setting returns
    /// [`SapiError::EngineRetired`]; start a new process to recover.
    pub fn is_retired() -> bool {
        ENGINE_RETIRED.load(Ordering::Acquire)
    }

    pub(crate) fn retire() {
        ENGINE_RETIRED.store(true, Ordering::Release);
    }

    /// Returns `true` if PHP's interactive shell (`php -a`) is available.
    ///
    /// Requires a started engine built with the `readline` extension in a
    /// binary that exports `php_cli_get_shell_callbacks`. Always `false`
    /// before startup.
    pub fn has_interactive_shell() -> bool {
        // SAFETY: reads a C static that only module startup writes.
        unsafe { ffi::ripht_sapi_has_interactive_shell() }
    }

    /// Returns `true` if the PHP engine is started and neither shut down nor
    /// retired.
    ///
    /// Reports process-wide engine state rather than whether the current
    /// thread may enter right now.
    pub fn is_initialized() -> bool {
        PHP_INIT_RESULT
            .get()
            .map(|result| result.is_ok())
            .unwrap_or(false)
            && !ENGINE_SHUT_DOWN.load(Ordering::Acquire)
            && !ENGINE_RETIRED.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::process::Command;

    struct RecursivePanicPayload;

    impl Drop for RecursivePanicPayload {
        fn drop(&mut self) {
            std::panic::panic_any(RecursivePanicPayload);
        }
    }

    #[test]
    fn contained_panic_payload_is_never_dropped() {
        let outcome = std::panic::catch_unwind(|| {
            std::panic::panic_any(RecursivePanicPayload);
        });

        assert_eq!(forget_panic_or_else(outcome, || 41), 41);
        assert_eq!(
            forget_panic_or_else(std::panic::catch_unwind(|| 42), || 0),
            42
        );
    }

    #[test]
    fn startup_environment_mask_restores_on_rust_unwind() {
        if std::env::var_os("RIPHT_STARTUP_MASK_CHILD").is_some() {
            let phprc = std::env::var_os("PHPRC");
            let scan_dir = std::env::var_os("PHP_INI_SCAN_DIR");

            let outcome = std::panic::catch_unwind(|| {
                // SAFETY: This test runs alone in a dedicated child process.
                let _mask = unsafe { StartupEnvironmentMask::new() };
                assert!(std::env::var_os("PHPRC").is_none());
                assert!(std::env::var_os("PHP_INI_SCAN_DIR").is_none());
                panic!("test Rust unwind");
            });

            assert!(outcome.is_err());
            assert_eq!(std::env::var_os("PHPRC"), phprc);
            assert_eq!(std::env::var_os("PHP_INI_SCAN_DIR"), scan_dir);
            return;
        }

        #[cfg(unix)]
        let saved_phprc = {
            use std::os::unix::ffi::OsStringExt;
            OsString::from_vec(vec![b's', b'a', b'v', b'e', b'd', 0x80])
        };
        #[cfg(not(unix))]
        let saved_phprc = OsString::from("saved-php-config");

        let output = Command::new(
            std::env::current_exe().expect("test executable"),
        )
        .args([
            "--exact",
            "sapi::tests::startup_environment_mask_restores_on_rust_unwind",
            "--test-threads=1",
        ])
        .env("RIPHT_STARTUP_MASK_CHILD", "1")
        .env("PHPRC", saved_phprc)
        .env_remove("PHP_INI_SCAN_DIR")
        .output()
        .expect("child test should run");

        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    #[test]
    fn an_inner_entry_is_refused_from_another_thread_while_php_runs() {
        let _test = ENGINE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let outer = enter_engine(EntryKind::Outer)
            .expect("outer entry should claim an idle engine");
        let handoff = EngineHandoff::begin();

        std::thread::spawn(|| {
            assert!(matches!(
                enter_engine(EntryKind::Inner),
                Err(SapiError::WrongThread)
            ));
        })
        .join()
        .expect("the foreign thread should exit cleanly");

        let inner = enter_engine(EntryKind::Inner)
            .expect("a callback on the thread running PHP enters");
        assert!(matches!(*occupancy(), Occupancy::InRipht { depth: 1, .. }));
        drop(inner);
        assert!(matches!(*occupancy(), Occupancy::InPhp { .. }));
        drop(handoff);
        assert!(matches!(*occupancy(), Occupancy::InRipht { depth: 1, .. }));
        drop(outer);
        assert_eq!(*occupancy(), Occupancy::Idle);
    }

    #[test]
    fn an_outer_entry_refuses_same_thread_reentry() {
        let _test = ENGINE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let outer = enter_engine(EntryKind::Outer)
            .expect("outer claims an idle engine");

        assert!(matches!(
            enter_engine(EntryKind::Outer),
            Err(SapiError::ReentrantCall)
        ));
        let inner = enter_engine(EntryKind::Inner)
            .expect("inner nests in this thread's span");
        assert!(matches!(*occupancy(), Occupancy::InRipht { depth: 2, .. }));
        let setting = enter_engine(EntryKind::Setting)
            .expect("a setting nests in this thread's span");
        assert!(matches!(*occupancy(), Occupancy::InRipht { depth: 3, .. }));

        drop(setting);
        drop(inner);
        drop(outer);
        assert_eq!(*occupancy(), Occupancy::Idle);
    }

    #[test]
    fn a_setting_is_refused_while_php_runs_and_from_another_thread() {
        let _test = ENGINE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let outer = enter_engine(EntryKind::Outer)
            .expect("outer claims an idle engine");

        std::thread::spawn(|| {
            assert!(matches!(
                enter_engine(EntryKind::Setting),
                Err(SapiError::WrongThread)
            ));
        })
        .join()
        .expect("probe thread");

        let handoff = EngineHandoff::begin();
        std::thread::spawn(|| {
            assert!(matches!(
                enter_engine(EntryKind::Setting),
                Err(SapiError::WrongThread)
            ));
        })
        .join()
        .expect("probe thread");
        assert!(matches!(
            enter_engine(EntryKind::Setting),
            Err(SapiError::WrongThread)
        ));

        drop(handoff);
        drop(outer);
        let idle = enter_engine(EntryKind::Setting)
            .expect("a setting claims an idle engine");
        drop(idle);
        assert_eq!(*occupancy(), Occupancy::Idle);
    }
}
