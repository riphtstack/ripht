//! Core SAPI implementation and PHP lifecycle management.
//!
//! Handles module startup/shutdown (MINIT/MSHUTDOWN), callback registration,
//! and provides the primary `Engine` interface for script execution.
//!
//! Adheres to the Common Gateway Interface (CGI) Version 1.1 specification for environment variable semantics.
//!
//! ## Specification Compliance
//!
//! This SAPI implements CGI/1.1 meta-variable conventions as defined in:
//! - [RFC 3875 - The Common Gateway Interface (CGI) Version 1.1](https://datatracker.ietf.org/doc/html/rfc3875)
//!
//! Specifically:
//! - Section 4.1: Request Meta-Variables
//! - Section 4.1.4: `GATEWAY_INTERFACE` set to `CGI/1.1`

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
pub mod config;
mod executor;
pub(crate) mod ffi;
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

/// Errors from SAPI initialization and configuration.
#[derive(Debug, Clone, Error)]
#[non_exhaustive]
pub enum SapiError {
    /// A live-engine operation ran before the engine started.
    #[error("PHP engine not initialized")]
    NotInitialized,

    /// Engine startup failed; the message carries the stage that failed.
    #[error("PHP initialization failed: {0}")]
    InitializationFailed(String),

    /// [`Engine::configure`] came after the first initialization attempt.
    ///
    /// Initialization is process-global and one-shot, so configuration closes
    /// whether that attempt succeeds or fails.
    #[error(
        "PHP initialization was already attempted — configure() must be called before start(), executor(), or execution"
    )]
    AlreadyInitialized,

    /// [`Engine::configure`] was called twice.
    #[error("SAPI already configured — configure() can only be called once")]
    AlreadyConfigured,

    /// Configured SAPI name contains a null byte.
    #[error("SAPI name contains null byte: {0:?}")]
    InvalidSapiName(String),

    /// Configured pretty name contains a null byte.
    #[error("pretty name contains null byte: {0:?}")]
    InvalidPrettyName(String),

    /// Configured server-software string contains a null byte.
    #[error("server software string contains null byte: {0:?}")]
    InvalidServerSoftware(String),

    /// INI key contains a null byte.
    #[error("INI key contains null byte")]
    InvalidIniKey,

    /// INI value contains a null byte.
    #[error("INI value contains null byte")]
    InvalidIniValue,

    /// Module-level INI directive has an invalid key or value shape.
    #[error(transparent)]
    InvalidIniDirective(#[from] IniDirectiveError),

    /// Configured `php.ini` path contains a null byte.
    #[error("INI path contains null byte")]
    InvalidIniPath,

    /// Configured executable location contains a null byte.
    #[error("executable location contains null byte")]
    InvalidExecutableLocation,

    /// Automatic execute-session tracing requested more nodes than the native
    /// tracer can represent.
    #[error(
        "automatic trace node limit {requested} exceeds the engine maximum {maximum}"
    )]
    AutomaticTraceNodeLimitExceedsMaximum {
        /// Requested automatic per-session bound.
        requested: u32,
        /// Compiled native tracer ceiling.
        maximum: u32,
    },

    /// A native function shares its name with another PHP function.
    ///
    /// PHP registers a native table all or none: one name that is already
    /// taken unregisters every function from that table, Ripht's own
    /// `fastcgi_finish_request` included. Names differing only in ASCII case
    /// share a name. Two raise sites produce this error. A duplicate inside the
    /// caller's own table is raised while resolving the configuration, before
    /// PHP starts. A name that PHP or one of its extensions already registered
    /// is raised after module startup, once the table has been looked up.
    #[error(
        "native function {name:?} shares a name with another PHP function; \
         PHP registers additional native functions all or none"
    )]
    NativeFunctionCollision {
        /// The colliding name, as the configured table spells it.
        name: String,
    },

    /// A native function has a name a PHP script could not declare, or an
    /// [`OwnedFunction`](crate::native::OwnedFunction) was built with
    /// malformed arginfo; `reason` says how.
    #[error("native function {name:?} is invalid: {reason}")]
    InvalidNativeFunction {
        /// The function name, lossily decoded.
        name: String,
        /// What is wrong with it.
        reason: &'static str,
    },

    /// PHP had no reserved function slot left for native functions.
    ///
    /// Each [`OwnedFunction`](crate::native::OwnedFunction) finds its closure,
    /// and each raw [`Function`](crate::native::Function) its handler, through
    /// one `reserved[]` slot of PHP's internal function struct, and
    /// `zend_get_resource_handle` hands out a fixed number of those
    /// (`ZEND_MAX_RESERVED_RESOURCES`, 6) per process, shared with Zend
    /// extensions and anything a startup hook claimed. Startup is refused
    /// rather than leave the functions unbound, and the engine is shut down
    /// again.
    #[error(
        "no reserved function slot is free for native functions: \
         zend_get_resource_handle() returned -1"
    )]
    NativeSlotUnavailable,

    /// A table handed to
    /// [`native::configure_classes`](crate::native::configure_classes) is
    /// malformed; `reason` says how.
    #[error("native class {name:?} is invalid: {reason}")]
    InvalidNativeClass {
        /// The class name, as the table spells it.
        name: String,
        /// What is wrong with it.
        reason: &'static str,
    },

    /// A configured native class shares its name with a class PHP or an
    /// extension already declared.
    ///
    /// Registering it would silently replace the existing class, so module
    /// startup refuses it instead and the engine is shut down again.
    #[error(
        "native class {name:?} shares a name with a class PHP already declares"
    )]
    NativeClassCollision {
        /// The colliding name, as the table spells it.
        name: String,
    },

    /// PHP refused the INI change (unknown key or not runtime-changeable).
    #[error("Failed to set INI: {0}")]
    IniSetFailed(String),

    /// The engine's linked PHP symbols are unavailable (build contract
    /// violation — should not occur in a correctly built binary).
    #[error(
        "PHP engine symbols unavailable. The crate statically links a PHP prefix at build \
         time (RIPHT_PHP_SAPI_PREFIX, containing lib/libphp.a, include/php/, and the \
         target-required link-plan source); see README \"Getting a PHP prefix\""
    )]
    LibraryNotFound,

    /// [`Engine::shutdown`] ran; the engine cannot restart in-process.
    #[error(
        "PHP engine has been shut down; the non-ZTS engine cannot restart in this process"
    )]
    ShutDown,

    /// A request's startup failed earlier in this process, so the engine runs no
    /// further request. A host replaces the process.
    #[error(
        "PHP engine is retired: a request's startup failed in this process, so no further \
         request may run; start a new process"
    )]
    EngineRetired,

    /// An execute was called from inside an engine call on the same thread
    /// outside script execution, such as a request hook or a native, or a start
    /// from a startup hook. The non-ZTS engine cannot nest requests. While PHP
    /// runs, the same call is refused with [`SapiError::WrongThread`].
    #[error(
        "engine call made from inside an engine call on this thread (a hook, native, or \
         startup hook); the non-ZTS engine cannot nest requests"
    )]
    ReentrantCall,

    /// Another thread is inside the engine or running PHP — see the crate docs'
    /// thread model.
    ///
    /// Executions may use different threads one after another; within one,
    /// PHP's callbacks must arrive on the thread running it.
    #[error(
        "PHP call attempted while another thread is inside the engine or running PHP. This \
         non-ZTS build keeps request state in process globals, so engine calls must not \
         overlap, and PHP's callbacks must arrive on the thread running it"
    )]
    WrongThread,
}

/// Namespace for the embedded PHP engine.
///
/// The engine is a process-global singleton, so this is a namespace of
/// associated functions rather than a value you hold. Call
/// [`execute`](Self::execute) and friends directly for ordinary work; they
/// start the engine on demand. The process-wide engine admits one caller at a
/// time (see the crate docs'
/// [thread model](crate#one-engine-one-caller-at-a-time)).
///
/// Pick an execute method with the crate docs'
/// [decision table](crate#which-execute-method).
///
/// # Starting the engine
///
/// The execution methods ([`execute`](Self::execute) and family, and
/// [`executor`](Self::executor)) start the engine on demand, so the simple path
/// needs no explicit boot. The lifecycle methods do **not**: [`set_ini`](Self::set_ini),
/// [`get_ini`](Self::get_ini), [`set_trace_patterns`](Self::set_trace_patterns),
/// [`clear_trace_patterns`](Self::clear_trace_patterns), and
/// [`set_trace_enabled`](Self::set_trace_enabled) require a prior
/// [`start`](Self::start) and report [`SapiError::NotInitialized`] (or `None`
/// for `get_ini`) otherwise. Live INI or trace tuning on a cold engine is a
/// sequencing bug, so it is refused rather than silently booting. Configuration
/// is different: apply it before the first `start`, `executor`, or execution. Use
/// `configure(…)?; execute(…)?` for ordinary execution, or
/// `configure(…)?; start()?` when a process must prove PHP is ready before it
/// accepts work.
pub struct Engine {
    _marker: std::marker::PhantomData<*mut ()>,
}

impl Engine {
    /// Apply custom SAPI configuration before the first initialization attempt.
    ///
    /// Must be called before PHP initialization is first attempted. Returns
    /// [`SapiError::AlreadyInitialized`] after an initialization attempt,
    /// whether it succeeded or failed, or [`SapiError::AlreadyConfigured`] if
    /// `configure` was already called.
    ///
    /// Call this from a single thread during startup. `configure` is not
    /// internally synchronized against `start`, `executor`, or the execution
    /// methods: configuration racing any initialization path may be silently
    /// ignored (the engine reads defaults before the config lands). This
    /// matches the non-ZTS, single-threaded-init contract of the crate.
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

    /// Starts the process-global PHP engine, initializing it on the first call.
    ///
    /// The engine is a process singleton: this is the one gate that brings it
    /// up. `start` is idempotent against a healthy engine — a redundant call
    /// observes the already-initialized engine and returns `Ok(())` — so
    /// independent components may each call it defensively at startup. Set any
    /// configuration through [`Engine::configure`] *before* the first
    /// `start`, `executor`, or execution call. Execution APIs also start the
    /// engine, so an explicit `start` is optional for ordinary execution. Call
    /// it at a process boot boundary when PHP must be ready before the process
    /// accepts work.
    ///
    /// # Errors
    ///
    /// Returns [`SapiError::ShutDown`] after [`Engine::shutdown`],
    /// [`SapiError::EngineRetired`] after a failed request startup, and
    /// [`SapiError::WrongThread`] when another execution currently occupies the
    /// engine. From inside this thread's own engine call it returns `Ok(())`
    /// once the engine is up, and [`SapiError::ReentrantCall`] from a startup
    /// hook, which runs before it is. Initialization failures (for example a
    /// native-function name collision) surface here with their original detail.
    pub fn start() -> Result<(), SapiError> {
        Self::init(false)
    }

    /// Starts the engine without ambient `PHPRC` or `PHP_INI_SCAN_DIR` selectors.
    ///
    /// A configured [`SapiConfig::ini_path`] still applies. The process
    /// environment is restored exactly after the first initialization attempt,
    /// including a returned error or a Rust unwind. Later calls do not mask the
    /// environment again: they reuse a healthy engine or return the cached
    /// startup error.
    ///
    /// # Safety
    ///
    /// The caller must guarantee exclusive access to the process environment
    /// for the full duration of the first PHP initialization attempt. No other
    /// thread may read or write environment variables while the mask is active.
    /// PHP startup can terminate the process on a Zend bailout without an
    /// installed bailout target; this method does not alter that PHP contract.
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
                    Some(callbacks::ripht_sapi_send_headers);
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
                } else if !resolved.session_upload_progress
                    && ffi::ripht_sapi_session_upload_progress_enabled() != 0
                {
                    // An unbalanced quote or `${` in an earlier startup entry
                    // makes PHP's INI scanner swallow the forced line, and PHP
                    // ignores the parse error. Refuse rather than serve with
                    // upload progress on.
                    ffi::php_module_shutdown();
                    ffi::sapi_shutdown();

                    Err(SapiError::InitializationFailed(
                        "session.upload_progress.enabled is on after startup (CVE-2026-115560); \
                         an earlier INI entry left a quote or `${` open"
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

    /// Shuts down the PHP engine for the remainder of the process.
    ///
    /// Idempotent, and a no-op when the engine never initialized, failed to
    /// initialize, is currently occupied by another execution, or is called
    /// from inside this thread's own engine call (a hook or a native). After
    /// shutdown, [`Engine::is_initialized`] returns `false`, execution
    /// APIs fail with [`ExecutionError::ShutDown`], and
    /// [`Engine::start`] fails with [`SapiError::ShutDown`] — the
    /// non-ZTS engine cannot restart in-process.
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

    /// Sets a PHP INI value on the engine's current INI state.
    ///
    /// Requires a started engine ([`start`](Self::start)); unlike the execute
    /// methods it does not start one on demand.
    ///
    /// PHP's modified-INI bookkeeping may restore the previous value when
    /// a subsequent request shuts down — treat this as best-effort between
    /// requests, and prefer per-request overrides
    /// ([`ExecutionContext::ini`](crate::ExecutionContext)) for
    /// request-scoped needs.
    ///
    /// # Errors
    ///
    /// [`SapiError::NotInitialized`] before [`start`](Self::start);
    /// [`SapiError::WrongThread`] while a script runs or another thread is
    /// inside the engine; [`SapiError::InvalidIniKey`]/[`SapiError::InvalidIniValue`] for
    /// embedded null bytes; [`SapiError::IniSetFailed`] when PHP refuses
    /// the change (unknown key, or the entry is not changeable at runtime).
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

            let result = ffi::zend_alter_ini_entry_chars(
                name,
                value_cstr.as_ptr(),
                v_str.len(),
                ffi::ZEND_INI_USER | ffi::ZEND_INI_SYSTEM,
                ffi::ZEND_INI_STAGE_RUNTIME,
            );

            if result != ffi::SUCCESS {
                return Err(SapiError::IniSetFailed(
                    String::from_utf8(k_str).unwrap_or_default(),
                ));
            }

            Ok(())
        }
    }

    /// Reads a PHP INI value; `None` when the key is unknown, the engine is not
    /// started, or a script is running (a read then would race the script's
    /// own changes).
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

    /// Returns an [`Executor`] — the same execute methods, started once and then
    /// reused across several calls.
    ///
    /// Like the execute methods, this starts the engine on demand, so it does
    /// not report `NotInitialized`.
    ///
    /// # Errors
    ///
    /// [`SapiError::ShutDown`] after [`shutdown`](Self::shutdown), or
    /// [`SapiError::WrongThread`] when another thread occupies the engine.
    /// A startup failure surfaces here with its original detail.
    pub fn executor() -> Result<Executor, SapiError> {
        Executor::new()
    }

    /// Runs a script and returns the complete, buffered response.
    ///
    /// The simple path: body, headers, status, and diagnostics land in one
    /// [`ExecutionResult`]. The body is buffered without a size cap — use
    /// [`execute_streaming`](Self::execute_streaming) or
    /// [`execute_with_sink`](Self::execute_with_sink) for large output.
    ///
    /// # Errors
    ///
    /// [`ExecutionError::ScriptNotFound`] / [`ExecutionError::InvalidPath`]
    /// for bad script paths; [`ExecutionError::StartupFailed`] when the
    /// engine cannot start the request;
    /// [`ExecutionError::IniOverrideFailed`] when a per-request INI
    /// override does not apply; [`ExecutionError::Initialization`] when the
    /// engine cannot initialize; [`ExecutionError::ShutDown`] /
    /// [`ExecutionError::WrongThread`] for engine-state problems. A PHP-level
    /// failure (fatal error, non-zero `exit`) is **not** an `Err` — check the
    /// result's `exit_status`.
    pub fn execute(
        ctx: ExecutionContext,
    ) -> Result<ExecutionResult, ExecutionError> {
        Self::executor()
            .map_err(ExecutionError::from)?
            .execute(ctx)
    }

    /// Runs an inline, stdin, lint, info, or modules PHP CLI command.
    /// Construct the command with [`CliRequest`](crate::CliRequest).
    /// A PHP syntax/runtime failure returns an [`ExecutionResult`] with a
    /// nonzero exit status; source-preparation failures return an error.
    pub fn execute_cli(
        command: crate::CliCommand,
    ) -> Result<ExecutionResult, ExecutionError> {
        Self::executor()
            .map_err(ExecutionError::from)?
            .execute_cli(command)
    }

    /// Runs a PHP CLI command and calls `on_output` with each output chunk.
    /// The returned [`ExecutionResult`] has an empty body.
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

    /// [`execute_cli_streaming`](Self::execute_cli_streaming) whose callback
    /// says whether delivery goes on.
    ///
    /// [`SinkResult::Closed`] means the reader is gone, as a CLI's closed
    /// stdout is: PHP stops the script as php-cli does on a failed write,
    /// with exit status 255, unless it called `ignore_user_abort(true)`, in
    /// which case it runs on with `connection_status()` reporting the abort
    /// and its later output discarded. [`SinkResult::Abort`] ends delivery the
    /// same way. A chunk refused this way is the last one the callback sees.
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

    /// Runs a script, calling `on_output` with each chunk as PHP writes it.
    ///
    /// The returned [`ExecutionResult`] carries status, headers, and
    /// diagnostics; its body is empty because the chunks went to your
    /// callback.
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

    /// [`execute_streaming`](Self::execute_streaming) whose callback says
    /// whether delivery goes on.
    ///
    /// For a CLI context (one [`CliRequest`](crate::CliRequest) built), a
    /// refused chunk stops the script as [`execute_cli_streaming_fallible`](Self::execute_cli_streaming_fallible)
    /// describes. For a web context, PHP keeps running and its later output is
    /// discarded, as for any closed client.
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

    /// Runs a script with [`ExecutionHooks`] observing the lifecycle:
    /// request start, headers, status, messages, output, finish.
    ///
    /// Host-side hook panics tear the request down cleanly and propagate;
    /// engine-driven callback panics are contained and recorded on the
    /// result's `callback_panics`.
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

    /// Runs a script, streaming the response into a [`ResponseSink`] and
    /// returning an [`ExecutionReport`] describing the outcome.
    ///
    /// The host-grade path: your sink sees status, headers, body chunks,
    /// flushes, and finish/abort in order; the report tells you what
    /// happened (`php_success`, `timed_out`, `finalized_early`, ...). A sink
    /// that refuses a call stops a CLI script, as [`SinkResult`] describes.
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

    /// [`execute_with_sink`](Self::execute_with_sink) plus
    /// [`ExecutionOptions`]: a cooperative deadline, a shared
    /// [`ExecutionControl`](crate::ExecutionControl) for host-side
    /// cancellation, and request-scoped state for natives
    /// ([`ExecutionOptions::request_state`]).
    ///
    /// # Errors
    ///
    /// Same as [`execute`](Self::execute), plus
    /// [`ExecutionError::ControlAlreadyUsed`] when the options carry a
    /// control that already drove a request.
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

    /// Whether the engine registered the per-function tracer at startup.
    ///
    /// Boot-time and final: registration happens in a module MINIT, so a
    /// process that started without it cannot gain it. See
    /// [`SapiConfig::function_tracing`].
    #[must_use]
    pub fn trace_capability() -> bool {
        // SAFETY: reads a C static int; valid before and after boot.
        unsafe { ffi::ripht_tracer_registered() != 0 }
    }

    /// Replaces which functions are observed, taking effect on the next
    /// request.
    ///
    /// No restart is needed: the engine re-consults the selection once per
    /// distinct function per request, so a changed pattern set simply applies.
    ///
    /// A refused pattern clears the whole set and returns `Err`, so a partial
    /// selection can never take effect — half a trace filter is worse than
    /// none, because it looks like it worked.
    ///
    /// **This arms recording.** Setting patterns is the ordinary way to start
    /// tracing, so it would be surprising for the call to succeed and record
    /// nothing. Use [`Self::set_trace_enabled`] to pause without discarding the
    /// selection, and [`Self::clear_trace_patterns`] to stop entirely.
    ///
    /// Requires a started engine ([`start`](Self::start)); it does not start one
    /// on demand and errors before the engine is up.
    ///
    /// Called from a hook or native function of a request that carries its own
    /// [`ExecutionContext::trace_patterns`](crate::ExecutionContext::trace_patterns),
    /// this and the other trace settings take effect when that request ends.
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

    /// Stops observing anything, and disarms recording.
    ///
    /// Requires a started engine ([`start`](Self::start)).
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

    /// Arms or disarms recording without discarding the pattern set.
    ///
    /// Read in the engine's init handler, so a disarmed tracer installs no
    /// handlers at all rather than installing them and returning early.
    ///
    /// Requires a started engine ([`start`](Self::start)).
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

    /// Whether a failed request startup retired the engine for this process.
    ///
    /// A retired engine refuses every request and setting with
    /// [`SapiError::EngineRetired`]; a host replaces the process.
    pub fn is_retired() -> bool {
        ENGINE_RETIRED.load(Ordering::Acquire)
    }

    pub(crate) fn retire() {
        ENGINE_RETIRED.store(true, Ordering::Release);
    }

    /// Whether PHP's interactive shell (`php -a`) is available: the readline
    /// extension installs it at startup into callbacks it finds by name, so it
    /// exists only in an engine that has readline, running in a binary that
    /// exports `php_cli_get_shell_callbacks`. False before startup.
    pub fn has_interactive_shell() -> bool {
        // SAFETY: reads a C static that only module startup writes.
        unsafe { ffi::ripht_sapi_has_interactive_shell() }
    }

    /// True while the engine is initialized and not shut down.
    ///
    /// This asks about the engine, not about the caller. Whether *this* thread
    /// may enter right now is a separate question with its own answer, since a
    /// host is free to move one execution between threads.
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
