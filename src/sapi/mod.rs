//! Core SAPI implementation and PHP lifecycle management.
//!
//! Handles module startup/shutdown (MINIT/MSHUTDOWN), callback registration,
//! and provides the primary `RiphtSapi` interface for script execution.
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

use std::ffi::CString;
use std::os::raw::c_int;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread::ThreadId;

use thiserror::Error;

#[cfg(feature = "tracing")]
use tracing::{error, info, trace};

pub(crate) mod callbacks;
pub mod config;
mod executor;
pub(crate) mod ffi;
pub mod native;
pub(crate) mod native_functions;
pub(crate) mod response;
pub(crate) mod server_context;
pub(crate) mod server_vars;

pub use config::SapiConfig;
pub use executor::{ExecutionError, Executor};
pub use response::{BufferedResponseSink, StreamingResponseSink};
pub(crate) use server_vars::{ServerVars, ServerVarsCString};

use crate::execution::{
    ExecutionContext, ExecutionHooks, ExecutionOptions, ExecutionReport,
    ExecutionResult, ResponseSink,
};
use config::ResolvedConfig;

static PHP_INIT_RESULT: OnceLock<Result<(), SapiError>> = OnceLock::new();
static SAPI_CONFIG: OnceLock<SapiConfig> = OnceLock::new();
pub(crate) static RESOLVED_CONFIG: OnceLock<ResolvedConfig> = OnceLock::new();

/// Latched by [`RiphtSapi::shutdown`]; the engine never restarts in-process.
static ENGINE_SHUT_DOWN: AtomicBool = AtomicBool::new(false);

/// Thread currently pinned to the engine, with a liveness sentinel. The
/// non-ZTS engine stores request state in process globals, so PHP calls must
/// stay on one thread at a time; the `!Send`/`!Sync` handle marker cannot
/// stop a second thread from minting its own handle, which is why this is
/// checked at runtime. The pin follows the sentinel, not process lifetime:
/// while the pinned thread lives, other threads are refused; once it has
/// provably exited (its thread-local sentinel dropped), the next caller
/// re-pins between requests. A dead thread cannot hold an active request —
/// requests run synchronously on the pinned thread and the request guard
/// restores between-requests state even on unwind — so migration is safe.
/// This also keeps serial test harnesses working: libtest runs each test on
/// a fresh thread even with `--test-threads=1`.
static THREAD_PIN: Mutex<Option<(ThreadId, Weak<()>)>> = Mutex::new(None);

thread_local! {
    /// Dropped when the thread exits, killing the `Weak` in [`THREAD_PIN`].
    static THREAD_LIVENESS: Arc<()> = Arc::new(());
}

/// True on the pinned thread, pinning the caller when the slot is free or
/// the previously pinned thread has exited.
///
/// Both arms consult liveness, not just thread identity: a thread in TLS
/// teardown has already dropped its sentinel, and authorizing it on identity
/// alone would overlap with another thread re-pinning against the same dead
/// `Weak` — two threads authorized against non-ZTS globals at once. A caller
/// whose own sentinel is gone is refused, and re-pinning uses `try_with` so
/// TLS destruction gets a clean refusal instead of a panic.
pub(crate) fn on_init_thread() -> bool {
    let current = std::thread::current().id();
    let mut pin = THREAD_PIN
        .lock()
        .expect("thread pin lock");

    if let Some((thread, liveness)) = pin.as_ref() {
        if *thread == current {
            return liveness.upgrade().is_some();
        }

        if liveness.upgrade().is_some() {
            return false;
        }
    }

    match THREAD_LIVENESS.try_with(Arc::downgrade) {
        Ok(sentinel) => {
            *pin = Some((current, sentinel));
            true
        }
        Err(_) => false,
    }
}

/// Errors from SAPI initialization and configuration.
#[derive(Debug, Clone, Error)]
#[non_exhaustive]
pub enum SapiError {
    /// No engine exists yet — call [`RiphtSapi::instance`] first.
    #[error("PHP engine not initialized")]
    NotInitialized,

    /// Engine startup failed; the message carries the stage that failed.
    #[error("PHP initialization failed: {0}")]
    InitializationFailed(String),

    /// [`RiphtSapi::configure`] came after the engine already started.
    #[error("PHP engine already initialized — configure() must be called before instance()")]
    AlreadyInitialized,

    /// [`RiphtSapi::configure`] was called twice.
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

    /// Configured `php.ini` path contains a null byte.
    #[error("INI path contains null byte")]
    InvalidIniPath,

    /// Configured executable location contains a null byte.
    #[error("executable location contains null byte")]
    InvalidExecutableLocation,

    /// PHP refused the INI change (unknown key or not runtime-changeable).
    #[error("Failed to set INI: {0}")]
    IniSetFailed(String),

    /// The engine's linked PHP symbols are unavailable (build contract
    /// violation — should not occur in a correctly built binary).
    #[error(
        "PHP engine symbols unavailable. The crate statically links a PHP prefix at build \
         time (RIPHT_PHP_SAPI_PREFIX, containing lib/libphp.a, include/php/ and \
         bin/php-config); see README \"Getting a PHP prefix\""
    )]
    LibraryNotFound,

    /// [`RiphtSapi::shutdown`] ran; the engine cannot restart in-process.
    #[error(
        "PHP engine has been shut down; the non-ZTS engine cannot restart in this process"
    )]
    ShutDown,

    /// The call came from a thread other than the engine's (live) pinned
    /// thread — see the crate docs' thread model.
    #[error(
        "PHP call attempted while the engine is pinned to another live thread. This non-ZTS \
         build keeps request state in process globals, so all PHP calls must happen on one \
         thread — dedicate a thread to PHP and route work to it"
    )]
    WrongThread,
}

/// Finalizes the active PHP request response, if one is currently executing.
///
/// This is intended for host native functions that provide compatibility with
/// PHP runtimes such as FastCGI. It is a no-op outside an active request, a
/// no-op off the initializing thread (requests only ever run there), and
/// never unwinds across the caller's native boundary.
pub fn finish_current_request() -> bool {
    if !on_init_thread() || ENGINE_SHUT_DOWN.load(Ordering::Acquire) {
        return false;
    }

    callbacks::finish_current_request()
}

/// Handle to the embedded PHP engine. Initialize once, execute repeatedly.
///
/// Obtain one with [`instance`](Self::instance) (panicking) or
/// [`try_instance`](Self::try_instance) (fallible). The handle is `!Send` —
/// PHP runs on the thread that first initialized it, one request at a time
/// (see the crate docs' [thread model](crate#one-engine-one-thread)).
///
/// Pick an execute method with the crate docs'
/// [decision table](crate#which-execute-method).
pub struct RiphtSapi {
    _marker: std::marker::PhantomData<*mut ()>,
}

impl RiphtSapi {
    /// Apply custom SAPI configuration before the first [`RiphtSapi::instance()`] call.
    ///
    /// Must be called before PHP is initialized. Returns
    /// [`SapiError::AlreadyInitialized`] if PHP is already running or
    /// [`SapiError::AlreadyConfigured`] if `configure` was already called.
    ///
    /// Call this from a single thread during startup. `configure` and
    /// `instance` are not internally synchronized against each other: a
    /// `configure` racing a concurrent `instance` may be silently ignored
    /// (the engine reads defaults before the config lands). This matches the
    /// non-ZTS, single-threaded-init contract of the crate.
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

    /// Returns the engine handle, initializing PHP on first call.
    ///
    /// # Panics
    ///
    /// Panics if initialization fails, if the engine has been shut down, or
    /// if called from a thread other than the engine's pinned thread while
    /// that thread is still alive. Use
    /// [`RiphtSapi::try_instance`] for the fallible form.
    #[must_use]
    pub fn instance() -> Self {
        Self::try_instance().expect("SAPI initialization failure")
    }

    /// Fallible form of [`RiphtSapi::instance`].
    ///
    /// Returns [`SapiError::ShutDown`] after [`RiphtSapi::shutdown`] and
    /// [`SapiError::WrongThread`] when called off the initializing thread —
    /// the `!Send` handle marker cannot prevent a second thread from calling
    /// this constructor, so the thread contract is enforced here.
    pub fn try_instance() -> Result<Self, SapiError> {
        Self::init()
    }

    fn init() -> Result<Self, SapiError> {
        if ENGINE_SHUT_DOWN.load(Ordering::Acquire) {
            return Err(SapiError::ShutDown);
        }

        if !on_init_thread() {
            return Err(SapiError::WrongThread);
        }

        let init_result = PHP_INIT_RESULT.get_or_init(|| {
            #[cfg(feature = "tracing")]
            info!("Initializing RiphtSapi");

            let config = SAPI_CONFIG
                .get()
                .cloned()
                .unwrap_or_default();
            let resolved = config.resolve()?;
            let resolved = RESOLVED_CONFIG.get_or_init(|| resolved);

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

                ffi::sapi_module.ub_write =
                    Some(callbacks::ripht_sapi_ub_write);
                ffi::sapi_module.flush = Some(callbacks::ripht_sapi_flush);
                ffi::sapi_module.sapi_error = Some(ffi::ripht_sapi_error_shim);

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
                    Some(callbacks::ripht_sapi_register_server_variables);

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
                }

                ffi::sapi_module.input_filter =
                    Some(callbacks::ripht_sapi_input_filter);
                ffi::sapi_module.default_post_reader =
                    Some(callbacks::ripht_sapi_default_post_reader);
                ffi::sapi_module.treat_data =
                    Some(callbacks::ripht_sapi_treat_data);

                ffi::sapi_module.additional_functions = resolved
                    .native_functions
                    .as_ptr();

                #[cfg(feature = "tracing")]
                trace!("Starting SAPI");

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
                } else {
                    #[cfg(feature = "tracing")]
                    info!("SAPI module initialized");
                    Ok(())
                }
            }
        });

        match init_result {
            Ok(()) => Ok(Self {
                _marker: std::marker::PhantomData,
            }),
            // Clone the original error instead of wrapping it redundantly.
            // The error already contains descriptive context.
            Err(e) => Err(e.clone()),
        }
    }

    /// Shuts down the PHP engine for the remainder of the process.
    ///
    /// Idempotent, and a no-op when the engine never initialized, failed to
    /// initialize, or the caller is not on the initializing thread. After
    /// shutdown, [`RiphtSapi::is_initialized`] returns `false`, execution
    /// APIs fail with [`ExecutionError::NotInitialized`], and
    /// [`RiphtSapi::try_instance`] fails with [`SapiError::ShutDown`] — the
    /// non-ZTS engine cannot restart in-process.
    pub fn shutdown() {
        if PHP_INIT_RESULT
            .get()
            .map(Result::is_ok)
            != Some(true)
            || !on_init_thread()
            || ENGINE_SHUT_DOWN.swap(true, Ordering::AcqRel)
        {
            return;
        }

        // SAFETY: Runs at most once, on the initializing thread, after a
        // successful module init; the latch above is set first, so no
        // execution path can re-enter the engine once these begin.
        unsafe {
            ffi::php_module_shutdown();
            ffi::sapi_shutdown();
        }
    }

    /// Sets a PHP INI value on the engine's current INI state.
    ///
    /// PHP's modified-INI bookkeeping may restore the previous value when
    /// a subsequent request shuts down — treat this as best-effort between
    /// requests, and prefer per-request overrides
    /// ([`ExecutionContext::ini`](crate::ExecutionContext)) for
    /// request-scoped needs.
    ///
    /// # Errors
    ///
    /// [`SapiError::InvalidIniKey`]/[`SapiError::InvalidIniValue`] for
    /// embedded null bytes; [`SapiError::IniSetFailed`] when PHP refuses
    /// the change (unknown key, or the entry is not changeable at runtime).
    pub fn set_ini(
        &self,
        key: impl Into<Vec<u8>>,
        value: impl Into<Vec<u8>>,
    ) -> Result<(), SapiError> {
        let k_str = key.into();
        let v_str = value.into();

        let key_cstr = CString::new(k_str.clone())
            .map_err(|_| SapiError::InvalidIniKey)?;
        let value_cstr = CString::new(v_str.clone())
            .map_err(|_| SapiError::InvalidIniValue)?;

        unsafe {
            let init = ffi::zend_string_init_interned
                .expect("zend_string_init_interned is null");

            let name = init(key_cstr.as_ptr(), k_str.len(), true);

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

    /// Reads a PHP INI value; `None` when the key is unknown.
    pub fn get_ini(&self, key: &str) -> Option<String> {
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

    /// Borrows an [`Executor`] — the same execute methods without going
    /// through the handle each call.
    ///
    /// # Errors
    ///
    /// [`SapiError::NotInitialized`], [`SapiError::ShutDown`], or
    /// [`SapiError::WrongThread`] when the engine cannot execute.
    pub fn executor(&self) -> Result<Executor<'_>, SapiError> {
        Executor::new(self)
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
    /// override does not apply; [`ExecutionError::NotInitialized`] /
    /// [`ExecutionError::ShutDown`] / [`ExecutionError::WrongThread`] for
    /// engine-state problems. A PHP-level failure (fatal error, non-zero
    /// `exit`) is **not** an `Err` — check the result's `exit_status`.
    pub fn execute(
        &self,
        ctx: ExecutionContext,
    ) -> Result<ExecutionResult, ExecutionError> {
        self.executor()
            .map_err(ExecutionError::from)?
            .execute(ctx)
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
        &self,
        ctx: ExecutionContext,
        on_output: F,
    ) -> Result<ExecutionResult, ExecutionError>
    where
        F: FnMut(&[u8]) + 'static,
    {
        self.executor()
            .map_err(ExecutionError::from)?
            .execute_streaming(ctx, on_output)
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
        &self,
        ctx: ExecutionContext,
        hooks: H,
    ) -> Result<ExecutionResult, ExecutionError> {
        self.executor()
            .map_err(ExecutionError::from)?
            .execute_with_hooks(ctx, hooks)
    }

    /// Runs a script, streaming the response into a [`ResponseSink`] and
    /// returning an [`ExecutionReport`] describing the outcome.
    ///
    /// The host-grade path: your sink sees status, headers, body chunks,
    /// flushes, and finish/abort in order; the report tells you what
    /// happened (`php_success`, `timed_out`, `finalized_early`, ...).
    ///
    /// # Errors
    ///
    /// Same as [`execute`](Self::execute).
    pub fn execute_with_sink<S>(
        &self,
        ctx: ExecutionContext,
        sink: S,
    ) -> Result<ExecutionReport, ExecutionError>
    where
        S: ResponseSink + 'static,
    {
        self.executor()
            .map_err(ExecutionError::from)?
            .execute_with_sink(ctx, sink)
    }

    /// [`execute_with_sink`](Self::execute_with_sink) plus
    /// [`ExecutionOptions`]: a cooperative deadline and/or a shared
    /// [`ExecutionControl`](crate::ExecutionControl) for host-side
    /// cancellation.
    ///
    /// # Errors
    ///
    /// Same as [`execute`](Self::execute), plus
    /// [`ExecutionError::ControlAlreadyUsed`] when the options carry a
    /// control that already drove a request.
    pub fn execute_with_sink_and_options<S>(
        &self,
        ctx: ExecutionContext,
        sink: S,
        options: ExecutionOptions,
    ) -> Result<ExecutionReport, ExecutionError>
    where
        S: ResponseSink + 'static,
    {
        self.executor()
            .map_err(ExecutionError::from)?
            .execute_with_sink_and_options(ctx, sink, options)
    }

    /// Whether the engine registered the per-function tracer at startup.
    ///
    /// Boot-time and final: registration happens in a module MINIT, so a
    /// process that started without it cannot gain it. See
    /// [`SapiConfig::function_tracing`].
    #[must_use]
    pub fn trace_capability(&self) -> bool {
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
    pub fn set_trace_patterns(
        &self,
        patterns: &crate::TracePatterns,
    ) -> Result<(), crate::TraceError> {
        self.engine_ready()?;
        if !self.trace_capability() {
            return Err(crate::TraceError::NotRegistered);
        }

        // SAFETY: engine-thread-only process-global state, checked above. Each
        // `CString` outlives its call; the shim parses into its own storage and
        // retains no pointer.
        unsafe {
            ffi::ripht_tracer_clear_patterns();
            for (kind, list) in
                [(0, patterns.includes()), (1, patterns.excludes())]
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
                        // Malformed, or an outcome the two sides disagree
                        // about — the same failure to the caller either way.
                        _ => {
                            ffi::ripht_tracer_clear_patterns();
                            return Err(crate::TraceError::InvalidPattern(
                                pattern.clone(),
                            ));
                        }
                    }
                }
            }
            ffi::ripht_tracer_set_enabled(1);
        }
        Ok(())
    }

    /// Stops observing anything, and disarms recording.
    pub fn clear_trace_patterns(&self) -> Result<(), crate::TraceError> {
        self.engine_ready()?;
        if !self.trace_capability() {
            return Err(crate::TraceError::NotRegistered);
        }
        // SAFETY: as above.
        unsafe {
            ffi::ripht_tracer_clear_patterns();
            ffi::ripht_tracer_set_enabled(0);
        }
        Ok(())
    }

    /// Arms or disarms recording without discarding the pattern set.
    ///
    /// Read in the engine's init handler, so a disarmed tracer installs no
    /// handlers at all rather than installing them and returning early.
    pub fn set_trace_enabled(
        &self,
        enabled: bool,
    ) -> Result<(), crate::TraceError> {
        self.engine_ready()?;
        if !self.trace_capability() {
            return Err(crate::TraceError::NotRegistered);
        }
        // SAFETY: as above.
        unsafe { ffi::ripht_tracer_set_enabled(c_int::from(enabled)) };
        Ok(())
    }

    /// Distinguishes why the engine cannot execute, for typed error paths.
    pub(crate) fn engine_ready(&self) -> Result<(), SapiError> {
        Self::currently_ready()
    }

    /// Checks a live engine without invoking lazy initialization.
    ///
    /// Native callbacks use this for request-local operations such as manual
    /// trace sessions. Calling `try_instance` there would be wrong before boot:
    /// it initializes PHP as a side effect instead of reporting that no engine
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

        if !on_init_thread() {
            return Err(SapiError::WrongThread);
        }

        Ok(())
    }

    /// True while the engine is initialized, not shut down, and the caller
    /// is on the initializing thread.
    pub fn is_initialized(&self) -> bool {
        PHP_INIT_RESULT
            .get()
            .map(|result| result.is_ok())
            .unwrap_or(false)
            && !ENGINE_SHUT_DOWN.load(Ordering::Acquire)
            && on_init_thread()
    }
}
