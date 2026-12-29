//! Request execution and [`ExecutionError`].
//!
//! Runs the PHP request lifecycle: `php_request_startup`, per-request INI
//! overrides, script or CLI command execution, trace collection, and
//! `php_request_shutdown`.

use std::any::TypeId;
use std::cell::{Cell, RefCell};
use std::ffi::c_int;
use std::rc::Rc;
use std::sync::{Mutex, PoisonError};
use std::thread::ThreadId;

use thiserror::Error;

#[cfg(feature = "tracing")]
use tracing::{debug, error, trace};

use super::SapiError;
use super::c_path;
use super::ffi;
use super::response::StreamingResponseSink;
use super::server_context::ServerContext;
use crate::adapters::cli::{CliCommand, CliCommandMode, CliLineAction, Source};
use crate::execution::{
    ExecutionContext, ExecutionHooks, ExecutionOptions, ExecutionReport,
    ExecutionResult, NoOpHooks, OutputAction, PrimaryScript, ResponseHeader,
    ResponseSink, SinkResult,
};

/// Errors returned when a PHP script or CLI command cannot be started or
/// executed.
///
/// PHP runtime errors, warnings, uncaught exceptions, and non-zero `exit()`
/// codes are **not** returned as `ExecutionError` — they come back inside
/// [`ExecutionResult`] or [`ExecutionReport`].
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ExecutionError {
    /// Per-request [`ExecutionContext::trace_patterns`] was invalid, or the
    /// engine booted without [`SapiConfig::function_tracing`](crate::SapiConfig::function_tracing).
    #[error(transparent)]
    Trace(crate::TraceError),

    /// The script path contains a NUL byte or cannot be passed to PHP.
    #[error("Invalid path: {0}")]
    InvalidPath(String),

    /// No file exists at the given script path.
    #[error("Script not found: {0}")]
    ScriptNotFound(std::path::PathBuf),

    /// PHP engine startup failed before the request began.
    #[error(transparent)]
    Initialization(SapiError),

    /// PHP's `php_request_startup` returned failure and retired the engine
    /// (see [`Engine::is_retired`](super::Engine::is_retired)).
    #[error("Request startup failed")]
    StartupFailed,

    /// Host process stdin could not be duplicated for a CLI stdin command.
    #[error("Process stdin is unavailable")]
    InputUnavailable,

    /// PHP's interactive shell (`php -a`) is unavailable in this build (see
    /// [`Engine::has_interactive_shell`](super::Engine::has_interactive_shell)).
    #[error("Interactive shell (-a) requires the readline extension.")]
    InteractiveShellUnavailable,

    /// PHP could not prepare an internal file handle for a CLI command.
    #[error("PHP command source could not be prepared")]
    CommandPreparationFailed,

    /// A CLI source file exists on disk but could not be opened for reading.
    #[error("Could not open input file: {}", .0.display())]
    SourceOpenFailed(std::path::PathBuf),

    /// The [`ExecutionControl`](crate::ExecutionControl) in
    /// [`ExecutionOptions`] already drove an earlier request; create a fresh
    /// control for each request.
    #[error("Execution control has already been used for a request")]
    ControlAlreadyUsed,

    /// [`Engine::shutdown`](super::Engine::shutdown) already ran; non-ZTS PHP
    /// cannot restart in the same process.
    #[error(
        "PHP engine has been shut down; the non-ZTS engine cannot restart in this process"
    )]
    ShutDown,

    /// Execution was started from inside an active engine call on the same
    /// thread (such as a request hook, native callback, or startup hook).
    #[error(
        "engine call made from inside an engine call on this thread (a hook, native, or \
         startup hook); the non-ZTS engine cannot nest requests"
    )]
    ReentrantCall,

    /// An earlier request failed during startup and retired the engine; start
    /// a new process (see [`Engine::is_retired`](super::Engine::is_retired)).
    #[error(
        "PHP engine is retired: a request's startup failed in this process, so no further \
         request may run; start a new process"
    )]
    EngineRetired,

    /// Another thread is currently using PHP, or an execute call arrived while
    /// PHP was running a script.
    #[error(
        "PHP call attempted while another caller is inside the engine; non-ZTS PHP \
         permits one engine call at a time"
    )]
    WrongThread,

    /// A `$_SERVER` entry contains a NUL byte in its name or in a value PHP
    /// reads as a C string (`REQUEST_METHOD`, `QUERY_STRING`, `CONTENT_TYPE`,
    /// `HTTP_COOKIE`, or a web request's `HTTP_AUTHORIZATION`).
    #[error(
        "server variable {name:?} holds a NUL byte where PHP reads a C string"
    )]
    InvalidServerVariable {
        /// Name of the rejected `$_SERVER` key.
        name: String,
    },

    /// An environment variable name or value contains a NUL byte.
    #[error(
        "environment variable {name:?} holds a NUL byte where PHP reads a C string"
    )]
    InvalidEnvironmentVariable {
        /// Name of the rejected environment variable.
        name: String,
    },

    /// A per-request INI override key or value contains a NUL byte.
    #[error(
        "INI override {key:?} holds a NUL byte where PHP reads a C string; refusing to run \
         the script without it"
    )]
    InvalidIniOverride {
        /// Key of the rejected INI override.
        key: String,
    },

    /// PHP rejected a per-request INI override (unknown directive or not
    /// changeable per request); the script is not run without it.
    #[error(
        "INI override {key:?} could not be applied; refusing to run the script without it"
    )]
    IniOverrideFailed {
        /// INI directive name that failed to apply.
        key: String,
    },
}

impl From<SapiError> for ExecutionError {
    fn from(error: SapiError) -> Self {
        match error {
            SapiError::ShutDown => Self::ShutDown,
            SapiError::EngineRetired => Self::EngineRetired,
            SapiError::ReentrantCall => Self::ReentrantCall,
            SapiError::WrongThread => Self::WrongThread,
            error => Self::Initialization(error),
        }
    }
}

/// The started engine behind the `execute*` methods of
/// [`Engine`](super::Engine), kept on the thread that started it.
pub(super) struct Executor {
    _marker: std::marker::PhantomData<*mut ()>,
}

impl Executor {
    pub(super) fn new() -> Result<Self, SapiError> {
        match super::Engine::ensure_ready() {
            Ok(()) => {}
            Err(SapiError::NotInitialized) => super::Engine::start()?,
            Err(error) => return Err(error),
        }

        Ok(Self {
            _marker: std::marker::PhantomData,
        })
    }

    /// Executes a script and buffers the response. See
    /// [`Engine::execute`](super::Engine::execute).
    pub fn execute(
        &self,
        ctx: ExecutionContext,
    ) -> Result<ExecutionResult, ExecutionError> {
        self.execute_with_hooks(ctx, NoOpHooks)
    }

    /// Executes a PHP CLI command (`php -r`, `-l`, `-i`, `-m`, `-v`, etc.) and
    /// buffers its output. See [`Engine::execute_cli`](super::Engine::execute_cli).
    pub fn execute_cli(
        &self,
        command: CliCommand,
    ) -> Result<ExecutionResult, ExecutionError> {
        self.run_cli(command, None)
    }

    /// Executes a PHP CLI command and streams output chunks to `on_output`.
    /// See [`Engine::execute_cli_streaming`](super::Engine::execute_cli_streaming).
    pub fn execute_cli_streaming<F>(
        &self,
        command: CliCommand,
        on_output: F,
    ) -> Result<ExecutionResult, ExecutionError>
    where
        F: FnMut(&[u8]) + 'static,
    {
        self.run_cli(
            command,
            Some(Box::new(StreamingResponseSink::new(on_output))),
        )
    }

    /// Streams PHP CLI command output to `on_output`, allowing the callback to
    /// stop delivery. See
    /// [`Engine::execute_cli_streaming_fallible`](super::Engine::execute_cli_streaming_fallible).
    pub fn execute_cli_streaming_fallible<F>(
        &self,
        command: CliCommand,
        on_output: F,
    ) -> Result<ExecutionResult, ExecutionError>
    where
        F: FnMut(&[u8]) -> SinkResult + 'static,
    {
        self.run_cli(
            command,
            Some(Box::new(StreamingResponseSink::fallible(on_output))),
        )
    }

    fn run_cli(
        &self,
        command: CliCommand,
        sink: Option<Box<dyn ResponseSink>>,
    ) -> Result<ExecutionResult, ExecutionError> {
        let CliCommand { mut context, mode } = command;
        let strings = context.take_request_strings()?;
        let path = match &mode {
            CliCommandMode::LintFile(path)
            | CliCommandMode::Strip(Some(path))
            | CliCommandMode::Highlight(Some(path)) => {
                if !path.exists() {
                    return Err(ExecutionError::ScriptNotFound(path.clone()));
                }
                Some(c_path(path)?)
            }
            // php-cli opens the script afresh for each line and reports a
            // missing one there.
            CliCommandMode::LineLoop {
                each: Some(CliLineAction::Script(path)),
                ..
            } => Some(c_path(path)?),
            _ => None,
        };
        let path_ptr = path
            .as_ref()
            .map_or(std::ptr::null(), |path| path.as_ptr());

        let _entry = super::Engine::enter_engine_scope()
            .map_err(ExecutionError::from)?;
        let server_ctx = match sink {
            Some(sink) => {
                ServerContext::from_context_with_sink(context, strings, sink)
            }
            None => ServerContext::from_context(context, strings),
        };

        // SAFETY: The boxed context remains installed until RequestGuard
        // finishes shutdown. The C helpers contain PHP bailouts before they
        // return to Rust, including syntax and runtime fatals.
        unsafe {
            let ctx_ptr = Box::into_raw(server_ctx);
            ffi::sapi_globals.server_context = ctx_ptr as *mut std::ffi::c_void;
            Self::setup_globals(&*ctx_ptr);
            let mut guard = RequestGuard::new(ctx_ptr);

            if ffi::php_request_startup() == ffi::FAILURE {
                return Err(guard.fail_startup());
            }
            guard.started();

            Self::apply_ini_overrides(&*ctx_ptr)?;
            Self::register_cli_file_handles();
            ffi::ripht_sapi_set_skip_shebang(1);
            ffi::ripht_sapi_disable_script_chdir();

            let handoff = super::EngineHandoff::begin();
            let result = match &mode {
                CliCommandMode::Inline(Source(code)) => {
                    ffi::ripht_sapi_execute_inline(
                        code.as_ptr().cast(),
                        code.len(),
                    )
                }
                CliCommandMode::Stdin => ffi::ripht_sapi_execute_stdin(),
                CliCommandMode::LintFile(_) => ffi::ripht_sapi_lint_file(
                    path.as_ref()
                        .expect("lint path validated")
                        .as_ptr(),
                ),
                CliCommandMode::LintStdin => ffi::ripht_sapi_lint_stdin(),
                CliCommandMode::LineLoop { begin, each, end } => {
                    let (begin, begin_len) = code_parts(
                        begin
                            .as_ref()
                            .map(|Source(code)| code.as_slice()),
                    );
                    let run = match each {
                        Some(CliLineAction::Code(code)) => {
                            Some(code.as_slice())
                        }
                        _ => None,
                    };
                    let (run, run_len) = code_parts(run);
                    let (end, end_len) = code_parts(
                        end.as_ref()
                            .map(|Source(code)| code.as_slice()),
                    );
                    ffi::ripht_sapi_process_stdin(
                        begin, begin_len, run, run_len, path_ptr, end, end_len,
                    )
                }
                CliCommandMode::Strip(_) => ffi::ripht_sapi_strip(path_ptr),
                CliCommandMode::Interactive => ffi::ripht_sapi_interactive(),
                CliCommandMode::Highlight(_) => {
                    ffi::ripht_sapi_highlight(path_ptr)
                }
                CliCommandMode::Info => ffi::ripht_sapi_print_info(),
                CliCommandMode::Version => ffi::ripht_sapi_print_version(),
                CliCommandMode::IniConfig => ffi::ripht_sapi_print_ini_config(),
                CliCommandMode::IniDiff => ffi::ripht_sapi_print_ini_diff(),
                CliCommandMode::Modules => ffi::ripht_sapi_print_modules(),
                CliCommandMode::ModuleInfo(name) => {
                    ffi::ripht_sapi_print_module_info(
                        name.as_ptr().cast(),
                        name.len(),
                    )
                }
            };
            drop(handoff);

            match ffi::CliCommandStatus::try_from(result) {
                Ok(ffi::CliCommandStatus::InputUnavailable) => {
                    return Err(ExecutionError::InputUnavailable);
                }
                Ok(ffi::CliCommandStatus::InteractiveUnavailable) => {
                    return Err(ExecutionError::InteractiveShellUnavailable);
                }
                Ok(ffi::CliCommandStatus::PreparationFailed) => {
                    return Err(ExecutionError::CommandPreparationFailed);
                }
                Ok(ffi::CliCommandStatus::SourceOpenFailed) => {
                    let (CliCommandMode::LintFile(path)
                    | CliCommandMode::Strip(Some(path))
                    | CliCommandMode::Highlight(Some(path))) = mode
                    else {
                        unreachable!("only a named source opens a path")
                    };
                    return Err(ExecutionError::SourceOpenFailed(path));
                }
                Ok(
                    ffi::CliCommandStatus::Ok | ffi::CliCommandStatus::Failure,
                )
                | Err(_) => {}
            }

            let (mut server_ctx, exit_status) = guard.finish();
            server_ctx.finalize_response();
            let body = server_ctx.take_response_output();

            Ok((*server_ctx).into_result(exit_status, body))
        }
    }

    /// Executes a script and streams output chunks to `on_output`. See
    /// [`Engine::execute_streaming`](super::Engine::execute_streaming).
    pub fn execute_streaming<F>(
        &self,
        ctx: ExecutionContext,
        on_output: F,
    ) -> Result<ExecutionResult, ExecutionError>
    where
        F: FnMut(&[u8]) + 'static,
    {
        self.stream(ctx, Box::new(StreamingResponseSink::new(on_output)))
    }

    /// Streams script output to `on_output`, allowing the callback to stop
    /// delivery. See
    /// [`Engine::execute_streaming_fallible`](super::Engine::execute_streaming_fallible).
    pub fn execute_streaming_fallible<F>(
        &self,
        ctx: ExecutionContext,
        on_output: F,
    ) -> Result<ExecutionResult, ExecutionError>
    where
        F: FnMut(&[u8]) -> SinkResult + 'static,
    {
        self.stream(ctx, Box::new(StreamingResponseSink::fallible(on_output)))
    }

    fn stream(
        &self,
        mut ctx: ExecutionContext,
        sink: Box<dyn ResponseSink>,
    ) -> Result<ExecutionResult, ExecutionError> {
        #[cfg(feature = "tracing")]
        debug!(
            script_path = %ctx.script_path.display(),
            "Executing PHP (streaming)"
        );

        // Held for the whole execution: the engine is this thread's until the
        // guard drops, and the hand-off around `php_execute_script` lets PHP
        // call back in on whatever thread the host is using.
        let _entry = super::Engine::enter_engine_scope()
            .map_err(ExecutionError::from)?;
        // SAFETY: `_entry` holds the engine until after the scope drops.
        let trace_scope =
            unsafe { super::TraceScope::apply(ctx.trace_patterns.take())? };

        if !ctx.script_path.exists() {
            return Err(ExecutionError::ScriptNotFound(ctx.script_path));
        }

        let script = ctx.primary_script()?;
        let strings = ctx.take_request_strings()?;

        let server_ctx =
            ServerContext::from_context_with_sink(ctx, strings, sink);

        // SAFETY: Ownership transfer for request execution. ServerContext is boxed,
        // stored in sapi_globals.server_context, then reclaimed by the guard after
        // php_request_shutdown — on both return and unwind paths.
        unsafe {
            let ctx_ptr = Box::into_raw(server_ctx);
            ffi::sapi_globals.server_context = ctx_ptr as *mut std::ffi::c_void;
            Self::setup_globals(&*ctx_ptr);
            let mut guard = RequestGuard::new(ctx_ptr);
            guard.trace_request(&trace_scope);

            if ffi::php_request_startup() == ffi::FAILURE {
                return Err(guard.fail_startup());
            }
            guard.started();

            Self::apply_ini_overrides(&*ctx_ptr)?;
            Self::register_cli_file_handles();
            Self::run_script(&script, &*ctx_ptr)?;

            let (server_ctx, exit_status) = guard.finish();
            server_ctx.finalize_response();

            Ok((*server_ctx).into_result(exit_status, Vec::new()))
        }
    }

    /// Executes a script and streams status, headers, and body into `sink`.
    /// See [`Engine::execute_with_sink`](super::Engine::execute_with_sink).
    pub fn execute_with_sink<S>(
        &self,
        ctx: ExecutionContext,
        sink: S,
    ) -> Result<ExecutionReport, ExecutionError>
    where
        S: ResponseSink + 'static,
    {
        self.execute_with_sink_and_options(
            ctx,
            sink,
            ExecutionOptions::default(),
        )
    }

    /// Executes a script with a [`ResponseSink`] and [`ExecutionOptions`]. See
    /// [`Engine::execute_with_sink_and_options`](super::Engine::execute_with_sink_and_options).
    pub fn execute_with_sink_and_options<S>(
        &self,
        mut ctx: ExecutionContext,
        sink: S,
        options: ExecutionOptions,
    ) -> Result<ExecutionReport, ExecutionError>
    where
        S: ResponseSink + 'static,
    {
        #[cfg(feature = "tracing")]
        debug!(
            script_path = %ctx.script_path.display(),
            "Executing PHP with response sink"
        );

        // Held for the whole execution: the engine is this thread's until the
        // guard drops, and the hand-off around `php_execute_script` lets PHP
        // call back in on whatever thread the host is using.
        let _entry = super::Engine::enter_engine_scope()
            .map_err(ExecutionError::from)?;
        // SAFETY: `_entry` holds the engine until after the scope drops.
        let trace_scope =
            unsafe { super::TraceScope::apply(ctx.trace_patterns.take())? };

        if !ctx.script_path.exists() {
            return Err(ExecutionError::ScriptNotFound(ctx.script_path));
        }

        let script = ctx.primary_script()?;
        let strings = ctx.take_request_strings()?;

        let traces = options.traces();
        let Some((control, request_state)) = options.into_parts() else {
            return Err(ExecutionError::ControlAlreadyUsed);
        };

        let server_ctx = ServerContext::from_context_with_sink_and_options(
            ctx,
            strings,
            Box::new(sink),
            control,
            request_state,
        );

        // SAFETY: Same ownership transfer pattern as execute_streaming.
        unsafe {
            let ctx_ptr = Box::into_raw(server_ctx);
            ffi::sapi_globals.server_context = ctx_ptr as *mut std::ffi::c_void;
            Self::setup_globals(&*ctx_ptr);
            let mut guard = RequestGuard::new(ctx_ptr);
            guard.trace_request(&trace_scope);
            if !traces {
                guard.skip_trace_session();
            }

            #[cfg(feature = "tracing")]
            trace!("Starting PHP request");

            let startup_result = ffi::php_request_startup();

            if startup_result == ffi::FAILURE {
                #[cfg(feature = "tracing")]
                error!("Request startup failed");
                return Err(guard.fail_startup());
            }
            guard.started();

            Self::apply_ini_overrides(&*ctx_ptr)?;
            Self::register_cli_file_handles();

            #[cfg(feature = "tracing")]
            trace!("Executing script");

            Self::run_script(&script, &*ctx_ptr)?;
            (*ctx_ptr).observe_control_state();

            #[cfg(feature = "tracing")]
            trace!("Shutting down request");

            let (server_ctx, exit_status) = guard.finish();
            let success = exit_status == 0;

            server_ctx.finalize_response();

            Ok((*server_ctx).into_report(exit_status, success))
        }
    }

    /// Executes a script with [`ExecutionHooks`]. See
    /// [`Engine::execute_with_hooks`](super::Engine::execute_with_hooks).
    pub fn execute_with_hooks<H: ExecutionHooks + 'static>(
        &self,
        mut ctx: ExecutionContext,
        hooks: H,
    ) -> Result<ExecutionResult, ExecutionError> {
        #[cfg(feature = "tracing")]
        debug!(
            script_path = %ctx.script_path.display(),
            "Executing PHP"
        );

        // Held for the whole execution: the engine is this thread's until the
        // guard drops, and the hand-off around `php_execute_script` lets PHP
        // call back in on whatever thread the host is using.
        let _entry = super::Engine::enter_engine_scope()
            .map_err(ExecutionError::from)?;
        // SAFETY: `_entry` holds the engine until after the scope drops.
        let trace_scope =
            unsafe { super::TraceScope::apply(ctx.trace_patterns.take())? };

        if !ctx.script_path.exists() {
            return Err(ExecutionError::ScriptNotFound(ctx.script_path));
        }

        let script = ctx.primary_script()?;
        let strings = ctx.take_request_strings()?;
        let script_path = ctx.script_path.clone();

        let hooks = Rc::new(SharedHooks::new(hooks));
        hooks.call(H::on_context_created);

        let mut server_ctx = ServerContext::from_context(ctx, strings);
        let flush_hooks = Rc::clone(&hooks);
        server_ctx.set_flush_callback(move || flush_hooks.flush());

        // SAFETY: Same ownership transfer pattern as execute_streaming. Host
        // hook methods run inside the raw-pointer window; the guard restores
        // the between-requests engine state if one of them panics, so the
        // panic reaches the caller with the engine still usable.
        unsafe {
            let ctx_ptr = Box::into_raw(server_ctx);
            ffi::sapi_globals.server_context = ctx_ptr as *mut std::ffi::c_void;
            Self::setup_globals(&*ctx_ptr);
            let mut guard = RequestGuard::new(ctx_ptr);
            guard.trace_request(&trace_scope);

            hooks.call(H::on_request_starting);

            #[cfg(feature = "tracing")]
            trace!("Starting PHP request");

            let startup_result = ffi::php_request_startup();

            if startup_result == ffi::FAILURE {
                #[cfg(feature = "tracing")]
                error!("Request startup failed");
                return Err(guard.fail_startup());
            }
            guard.started();

            Self::apply_ini_overrides(&*ctx_ptr)?;
            Self::register_cli_file_handles();

            hooks.call(H::on_request_started);
            hooks.call(|hooks| hooks.on_script_executing(&script_path));

            #[cfg(feature = "tracing")]
            trace!("Executing script");

            Self::run_script(&script, &*ctx_ptr)?;
            let success = ffi::ripht_sapi_exit_status() == 0;
            hooks.call(|hooks| hooks.on_script_executed(success));

            hooks.call(H::on_request_finishing);

            #[cfg(feature = "tracing")]
            trace!("Shutting down request");

            let (mut server_ctx, exit_status) = guard.finish();
            server_ctx.finalize_response();

            let headers: Vec<ResponseHeader> = if TypeId::of::<H>()
                == TypeId::of::<NoOpHooks>()
            {
                server_ctx
                    .response_headers
                    .take()
            } else {
                server_ctx
                    .response_headers
                    .take()
                    .into_iter()
                    .filter(|h| {
                        hooks.call(|hooks| hooks.on_header(h.name(), h.value()))
                    })
                    .collect()
            };

            let status = server_ctx.status_code();
            hooks.call(|hooks| hooks.on_status(status));

            let messages = server_ctx.messages.take();
            for message in &messages {
                hooks.call(|hooks| hooks.on_php_message(message));
            }

            let output = server_ctx.take_response_output();

            let body = match hooks.call(|hooks| hooks.on_output(&output)) {
                OutputAction::Continue => output,
                OutputAction::Done => Vec::new(),
            };

            #[cfg(feature = "tracing")]
            debug!(
                status = status,
                body_len = body.len(),
                headers_count = headers.len(),
                messages_count = messages.len(),
                "{}",
                if success {
                    "Execution succeeded"
                } else {
                    "Execution failed"
                }
            );

            // The hooks path builds its result directly instead of through
            // `into_result`, so per-request recordings are carried over here
            // explicitly. Both are setter-populated rather than constructor
            // arguments, which means the compiler cannot flag a missed one —
            // add to this block whenever `into_result` gains something.
            let callback_panics = server_ctx.take_callback_panics();
            let trace = server_ctx.trace.take();

            let mut result = ExecutionResult::new(
                status,
                exit_status,
                body,
                headers,
                messages,
            );
            result.set_callback_panics(callback_panics);
            result.set_trace(trace);
            result.set_router_declined(
                server_ctx
                    .router_declined
                    .get(),
            );

            hooks.call(|hooks| hooks.on_request_finished(&result));

            Ok(result)
        }
    }

    /// Populates `sapi_globals.request_info` from the server context.
    unsafe fn setup_globals(ctx: &ServerContext) {
        // SAFETY: The caller holds exclusive NTS engine access, and `ctx`
        // outlives the request interval in which PHP reads these pointers.
        unsafe {
            ffi::sapi_globals
                .request_info
                .request_method = ctx.request_method_ptr();

            ffi::sapi_globals
                .request_info
                .content_type = ctx.content_type_ptr();

            ffi::sapi_globals
                .request_info
                .content_length = ctx.post_data.len() as i64;

            ffi::sapi_globals
                .request_info
                .query_string = ctx.query_string_ptr();

            // PHP only reads the path: `php_fopen_primary_script`, the one
            // function that frees it, is not called here.
            ffi::sapi_globals
                .request_info
                .path_translated = ctx
                .path_translated
                .as_ptr()
                .cast_mut();

            // php-cli starts with no response code, so `http_response_code()`
            // reads false.
            ffi::sapi_globals
                .sapi_headers
                .http_response_code = if ctx.is_cli() { 0 } else { 200 };

            // php-cli hands PHP its argv, and PHP registers `$argv`, `$argc`
            // and, after `REQUEST_TIME`, their `$_SERVER` copies; it builds
            // `$_SERVER` while the request starts rather than on first use.
            let (argc, argv) = ctx.request_argv();
            ffi::sapi_globals
                .request_info
                .argc = argc;
            ffi::sapi_globals
                .request_info
                .argv = argv;
            ffi::ripht_sapi_prepare_request_globals(c_int::from(ctx.is_cli()));
        }
    }

    /// Runs the PHP script via `php_execute_script`.
    ///
    /// # Outcome
    ///
    /// The engine's `bool` result is discarded, as PHP CLI, CGI and FPM
    /// discard it: `exit()` and `die()` unwind the script and make it false
    /// even when the exit status is 0, while every fatal error, parse error,
    /// uncaught exception and unopenable primary file already sets the exit
    /// status to 255. Callers read success from the exit status alone.
    ///
    /// # Bailout audit
    ///
    /// A fatal error in an INI change is caught in C
    /// (`ripht_sapi_change_ini_entry`) and fails the request with
    /// [`ExecutionError::IniOverrideFailed`].
    ///
    /// `php_execute_script` and `ripht_sapi_execute_router` catch what a
    /// script raises. The C calls before them (CLI stream, constant and argv
    /// registration) run no script and can only run out of memory: PHP then
    /// ends the process, as every SAPI does, because no `zend_try` is active
    /// for the error to jump to.
    unsafe fn run_script(
        script: &PrimaryScript,
        ctx: &ServerContext,
    ) -> Result<(), ExecutionError> {
        // SAFETY: The caller owns the initialized engine and active request,
        // and `ctx` is the request's installed context.
        unsafe {
            if let Some(router) = &ctx.router {
                let router_cstr = c_path(&router.script)?;
                ffi::ripht_sapi_set_skip_shebang(1);
                ffi::ripht_sapi_disable_script_chdir();
                ffi::ripht_sapi_script_arming();
                let handoff = super::EngineHandoff::begin();
                let declined =
                    ffi::ripht_sapi_execute_router(router_cstr.as_ptr());
                drop(handoff);
                // As php -S, which undoes the router's own `chdir()`.
                let _ = ctx.leave_script_directory();
                ctx.router_declined
                    .set(declined);
                if declined && !router.runs_script_on_decline {
                    ctx.decline_response();
                }
                if !declined || !router.runs_script_on_decline {
                    return Ok(());
                }
            }
            Self::run_primary_script(script, ctx);
        }
        Ok(())
    }

    /// Runs `script` as the request's primary script, in its directory.
    unsafe fn run_primary_script(script: &PrimaryScript, ctx: &ServerContext) {
        // SAFETY: The caller owns the initialized engine and active request.
        // `script` and the stack-local file handle live through every
        // synchronous PHP call below.
        unsafe {
            let mut file_handle = ffi::zend_file_handle::default();
            let path = script.path.as_ptr();
            #[cfg(unix)]
            let input = script.open_special_file();
            #[cfg(unix)]
            if input.is_null() {
                ffi::zend_stream_init_filename(&mut file_handle, path);
            } else {
                ffi::zend_stream_init_fp(&mut file_handle, input, path);
            }
            #[cfg(not(unix))]
            ffi::zend_stream_init_filename(&mut file_handle, path);
            file_handle.primary_script = 1;
            ffi::ripht_sapi_set_skip_shebang(1);

            ffi::ripht_sapi_disable_script_chdir();
            ffi::ripht_sapi_script_arming();
            if let Some(directory) = &script.directory {
                ctx.enter_script_directory(directory);
            }
            let handoff = super::EngineHandoff::begin();
            let _ = ffi::php_execute_script(&mut file_handle);
            drop(handoff);
            let _ = ctx.leave_script_directory();
            ffi::zend_destroy_file_handle(&mut file_handle);
        }
    }

    /// Clears request-related pointers to prevent stale access between requests.
    unsafe fn cleanup_globals() {
        // SAFETY: The caller holds exclusive NTS engine access after request
        // shutdown, so no PHP code can concurrently read these globals.
        unsafe {
            ffi::sapi_globals.server_context = std::ptr::null_mut();

            ffi::sapi_globals
                .request_info
                .content_type = std::ptr::null();

            ffi::sapi_globals
                .request_info
                .query_string = std::ptr::null_mut();

            ffi::sapi_globals
                .request_info
                .cookie_data = std::ptr::null_mut();

            ffi::sapi_globals
                .request_info
                .request_method = std::ptr::null();

            ffi::sapi_globals
                .request_info
                .path_translated = std::ptr::null_mut();

            ffi::sapi_globals
                .request_info
                .argc = 0;

            ffi::sapi_globals
                .request_info
                .argv = std::ptr::null_mut();
        }
    }

    /// Applies per-request INI overrides from the server context.
    ///
    /// A failed override fails the request: hosts use these for
    /// security-relevant settings (for example `open_basedir`), and
    /// running the script without one would be a silent policy bypass. Keys
    /// intern as request-lifetime strings (`permanent = false`) — a permanent
    /// interned string per request per key is a process-lifetime allocation
    /// that recurs on every request.
    unsafe fn apply_ini_overrides(
        ctx: &ServerContext,
    ) -> Result<(), ExecutionError> {
        // SAFETY: The caller holds the initialized engine during an active
        // request. PHP consumes each borrowed key and value synchronously.
        unsafe {
            if ctx.ini_overrides.is_empty() {
                return Ok(());
            }

            for (key, value) in &ctx.ini_overrides {
                let failed_key = || ExecutionError::IniOverrideFailed {
                    key: key
                        .to_string_lossy()
                        .into_owned(),
                };

                // SAFETY: Create an interned zend_string for the INI key.
                // CString::as_ptr() returns a valid null-terminated string.
                let name = ffi::ripht_sapi_string_init_interned(
                    key.as_ptr(),
                    key.as_bytes().len(),
                    false,
                );
                if name.is_null() {
                    return Err(failed_key());
                }

                // SAFETY: `name` is interned and `value` outlives the call; the
                // request has started, so PHP accepts runtime changes.
                let result = ffi::ripht_sapi_change_ini_entry(
                    name,
                    value.as_ptr(),
                    value.as_bytes().len(),
                );

                if result != ffi::SUCCESS {
                    return Err(failed_key());
                }
            }

            Ok(())
        }
    }

    unsafe fn register_cli_file_handles() {
        // SAFETY: The caller holds the initialized engine during request
        // setup; the C shim installs PHP-owned stream handles synchronously.
        unsafe {
            ffi::ripht_sapi_register_cli_file_handles();
        }
    }
}

/// A request's [`ExecutionHooks`], which PHP reaches again when it flushes.
///
/// A hook that changes a setting makes PHP warn, and the script's error handler
/// can flush: that `on_flush` runs once the hook in progress returns.
struct SharedHooks<H> {
    hooks: RefCell<H>,
    missed_flushes: Cell<u32>,
}

impl<H: ExecutionHooks> SharedHooks<H> {
    fn new(hooks: H) -> Self {
        Self {
            hooks: RefCell::new(hooks),
            missed_flushes: Cell::new(0),
        }
    }

    fn call<R>(&self, hook: impl FnOnce(&mut H) -> R) -> R {
        let mut hooks = self.hooks.borrow_mut();
        let answer = hook(&mut hooks);

        while let Some(left) = self
            .missed_flushes
            .get()
            .checked_sub(1)
        {
            self.missed_flushes.set(left);
            hooks.on_flush();
        }

        answer
    }

    fn flush(&self) {
        let idle = self
            .hooks
            .try_borrow_mut()
            .is_ok();
        if idle {
            self.call(H::on_flush);
        } else {
            self.missed_flushes
                .set(self.missed_flushes.get() + 1);
        }
    }
}

/// Whether this thread's request follows one on another thread, or is the
/// engine's first.
fn engine_changed_thread() -> bool {
    // The thread PHP's stack bounds describe; it mirrors the engine, which
    // keeps one set of them per process.
    static LAST_THREAD: Mutex<Option<ThreadId>> = Mutex::new(None);

    let current = std::thread::current().id();
    LAST_THREAD
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .replace(current)
        != Some(current)
}

/// Owns the boxed [`ServerContext`] while `sapi_globals.server_context`
/// points at it.
///
/// Every execute path hands the context to PHP as a raw pointer and runs
/// host code — hook methods, INI application — inside that window. If any of
/// it unwinds, `Drop` ends the PHP request, clears the globals, and frees the
/// context, so the panic reaches the caller with the engine back in its
/// between-requests state instead of wedged mid-request with a dangling
/// `server_context` and a leaked box.
struct RequestGuard {
    ctx_ptr: *mut ServerContext,
    trace_session: Option<u64>,
    reset_trace_state: bool,
    automatic_trace_node_limit: Option<std::num::NonZeroU32>,
    started: bool,
}

/// How a request reached teardown.
#[derive(Clone, Copy)]
enum RequestEnd {
    /// `php_request_startup` succeeded.
    Ran,
    /// `php_request_startup` failed.
    StartupFailed,
    /// Host code unwound before `php_request_startup` ran.
    NotStarted,
}

impl RequestGuard {
    /// # Safety
    ///
    /// `ctx_ptr` must come from `Box::into_raw` and be the pointer currently
    /// stored in `sapi_globals.server_context`.
    unsafe fn new(ctx_ptr: *mut ServerContext) -> Self {
        // SAFETY: The caller satisfies the pointer contract above and holds
        // exclusive engine access while trace session state is initialized.
        unsafe {
            // Before request startup, which already runs PHP: the stack-limit
            // detector's bounds must describe this thread.
            ffi::ripht_sapi_refresh_stack_limits(engine_changed_thread());
            ffi::ripht_bailout_clear();
            // As php-cli: the exit status starts at 0 before request startup,
            // and only `exit()`, a fatal error, a failed lint or a closed
            // stdout sets it.
            ffi::ripht_sapi_reset_exit_status();
            let resolved = super::RESOLVED_CONFIG.get();
            let automatic_trace_sessions =
                resolved.is_none_or(|config| config.automatic_trace_sessions);
            let automatic_trace_node_limit = resolved.map_or(
                super::config::DEFAULT_AUTOMATIC_TRACE_NODE_LIMIT,
                |config| config.automatic_trace_node_limit,
            );
            if automatic_trace_sessions {
                // A fatal error inside the previous request's shutdown can skip
                // the release of its trace. Reset detaches every surviving Fiber
                // before it frees the session the Fiber inherited.
                ffi::ripht_tracer_reset();
            }
            Self {
                ctx_ptr,
                trace_session: None,
                reset_trace_state: automatic_trace_sessions,
                automatic_trace_node_limit: (ffi::ripht_tracer_registered()
                    != 0
                    && automatic_trace_sessions)
                    .then_some(automatic_trace_node_limit),
                started: false,
            }
        }
    }

    /// Gives a request that brought its own selection a trace session, even
    /// when automatic sessions are off.
    fn trace_request(&mut self, scope: &super::TraceScope) {
        // SAFETY: reads a C static int.
        let registered = unsafe { ffi::ripht_tracer_registered() } != 0;
        if scope.is_applied()
            && registered
            && self
                .automatic_trace_node_limit
                .is_none()
        {
            self.automatic_trace_node_limit = Some(
                super::RESOLVED_CONFIG
                    .get()
                    .map_or(
                        super::config::DEFAULT_AUTOMATIC_TRACE_NODE_LIMIT,
                        |config| config.automatic_trace_node_limit,
                    ),
            );
        }
    }

    /// Leaves this request without a trace session.
    fn skip_trace_session(&mut self) {
        self.automatic_trace_node_limit = None;
    }

    /// Records that `php_request_startup` succeeded and begins the automatic
    /// trace session: before startup, the engine's Fiber pointers still name
    /// the last request's freed memory.
    fn started(&mut self) {
        self.started = true;
        if let Some(limit) = self.automatic_trace_node_limit {
            // SAFETY: the guard's request has started and this thread holds
            // the engine.
            self.trace_session = Some(unsafe {
                ffi::ripht_tracer_session_begin_limited(limit.get())
            })
            .filter(|session| *session != 0);
        }
    }

    /// Ends the PHP request and reclaims the context on the normal path.
    fn finish(self) -> (Box<ServerContext>, std::ffi::c_int) {
        let ctx_ptr = self.ctx_ptr;
        let trace_session = self.trace_session;
        let reset_trace_state = self.reset_trace_state;
        std::mem::forget(self);

        // SAFETY: Pointer validity guaranteed by `new`'s contract; `forget`
        // above ensures teardown runs exactly once.
        unsafe {
            Self::teardown(
                ctx_ptr,
                trace_session,
                reset_trace_state,
                RequestEnd::Ran,
            )
        }
    }

    /// Ends a request whose `php_request_startup` failed, then retires the
    /// engine: the half-started request may have left state a later request
    /// would read.
    fn fail_startup(self) -> ExecutionError {
        // First, so a panic in the teardown below cannot leave the engine
        // running.
        super::Engine::retire();
        let ctx_ptr = self.ctx_ptr;
        let trace_session = self.trace_session;
        let reset_trace_state = self.reset_trace_state;
        std::mem::forget(self);

        // SAFETY: as `finish`.
        unsafe {
            let _ = Self::teardown(
                ctx_ptr,
                trace_session,
                reset_trace_state,
                RequestEnd::StartupFailed,
            );
        }
        ExecutionError::StartupFailed
    }

    /// Ends the request, restores between-requests state, and reclaims the
    /// context, in order: request shutdown, exit status read, context reclaim,
    /// global cleanup.
    unsafe fn teardown(
        ctx_ptr: *mut ServerContext,
        trace_session: Option<u64>,
        reset_trace_state: bool,
        end: RequestEnd,
    ) -> (Box<ServerContext>, std::ffi::c_int) {
        // SAFETY: `ctx_ptr` is the unique Box allocation installed for this
        // request. Serialized shutdown ends all PHP access before reclamation.
        unsafe {
            ffi::sapi_globals.post_read = 1;
            match end {
                RequestEnd::Ran => {
                    ffi::php_request_shutdown(std::ptr::null_mut())
                }
                RequestEnd::StartupFailed => {
                    ffi::ripht_sapi_shutdown_failed_request()
                }
                RequestEnd::NotStarted => {}
            }
            // A shutdown function or a destructor can change it once more.
            let left_script_directory = (*ctx_ptr).leave_script_directory();
            ffi::ripht_tracer_forget_request_fibers();
            debug_assert!(
                !ffi::ripht_bailout_latched(),
                "every latched bailout is re-raised once Rust returns"
            );
            let exit_status = ffi::ripht_sapi_exit_status();
            ffi::sapi_globals.server_context = std::ptr::null_mut();

            // Detached here so the host's request state cannot outlive the
            // request whatever happens to the context afterwards, and dropped
            // last: a `Drop` that panics must find the engine already restored
            // and the context already reclaimed. On the guard's unwind path
            // that panic is contained like the sink's; on the normal path it
            // reaches the caller of the execute method.
            let request_state = (*ctx_ptr).take_request_state();

            // Finished after `php_request_shutdown`, so destructors and shutdown
            // functions are in the trace.
            let trace = trace_session
                .and_then(crate::execution::FunctionTrace::finish_session);
            if reset_trace_state {
                // Reset here rather than only before the next request: a bailout
                // inside request shutdown can skip ordinary cleanup, and reset
                // makes the next execution start with no attached Fiber.
                ffi::ripht_tracer_reset();
            }

            let mut server_ctx = Box::from_raw(ctx_ptr);
            server_ctx.trace = trace;
            Executor::cleanup_globals();

            drop(request_state);

            // Last, so that a subscriber finds the engine between requests.
            #[cfg(feature = "tracing")]
            if let Err(error) = left_script_directory {
                error!(
                    %error,
                    "the process cannot go back to the directory it was in before the request"
                );
            }
            #[cfg(not(feature = "tracing"))]
            let _ = left_script_directory;

            (server_ctx, exit_status)
        }
    }
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        // Unwind or early-return path: same teardown, context dropped here.
        //
        // Caught because this runs during an unwind on the panic path, and
        // teardown is not panic-free: it allocates while draining the call
        // tree, and dropping the context drops a host-supplied
        // `Box<dyn ResponseSink>` whose `Drop` is arbitrary. A panic there
        // during an unwind is a double panic, which aborts the process — on
        // precisely the path whose purpose is to let the first panic reach the
        // caller. Swallowing the second one keeps that promise; the engine
        // state it protects is already restored by the time any of the
        // fallible work runs.
        let ctx_ptr = self.ctx_ptr;
        let trace_session = self.trace_session;
        let reset_trace_state = self.reset_trace_state;
        let end = if self.started {
            RequestEnd::Ran
        } else {
            RequestEnd::NotStarted
        };
        let teardown_panicked = super::forget_panic_or_else(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // SAFETY: `ctx_ptr` came from `Box::into_raw` in `new` and is the
                // pointer PHP still holds; `drop` runs at most once per guard, and
                // `finish` forgets the guard rather than dropping it, so teardown
                // cannot run twice.
                unsafe {
                    let _ = Self::teardown(
                        ctx_ptr,
                        trace_session,
                        reset_trace_state,
                        end,
                    );
                }
            }))
            .map(|()| false),
            || true,
        );

        #[cfg(feature = "tracing")]
        if teardown_panicked {
            super::forget_panic_or_else(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    error!(
                        "request teardown panicked during unwind; the engine is \
                         between requests, but the response sink may not have been \
                         dropped cleanly"
                    );
                })),
                || (),
            );
        }

        #[cfg(not(feature = "tracing"))]
        let _ = teardown_panicked;
    }
}

/// Code as the pointer and length C takes; null for absent code.
fn code_parts(code: Option<&[u8]>) -> (*const std::ffi::c_char, usize) {
    code.map_or((std::ptr::null(), 0), |code| {
        (code.as_ptr().cast(), code.len())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_request_pointer_outlives_its_request() {
        // SAFETY: no request runs in this test, and every pointer is a static
        // string.
        unsafe {
            ffi::sapi_globals
                .request_info
                .request_method = c"POST".as_ptr();
            ffi::sapi_globals
                .request_info
                .content_type = c"text/plain".as_ptr();
            ffi::sapi_globals
                .request_info
                .query_string = c"a=b".as_ptr().cast_mut();
            ffi::sapi_globals
                .request_info
                .cookie_data = c"sid=1".as_ptr().cast_mut();
            ffi::sapi_globals
                .request_info
                .path_translated = c"/srv/index.php"
                .as_ptr()
                .cast_mut();
            let mut argv = [c"index.php"
                .as_ptr()
                .cast_mut()];
            ffi::sapi_globals
                .request_info
                .argc = 1;
            ffi::sapi_globals
                .request_info
                .argv = argv.as_mut_ptr();

            Executor::cleanup_globals();

            assert!(
                ffi::sapi_globals
                    .server_context
                    .is_null()
            );
            assert!(
                ffi::sapi_globals
                    .request_info
                    .request_method
                    .is_null()
            );
            assert!(
                ffi::sapi_globals
                    .request_info
                    .content_type
                    .is_null()
            );
            assert!(
                ffi::sapi_globals
                    .request_info
                    .query_string
                    .is_null()
            );
            assert!(
                ffi::sapi_globals
                    .request_info
                    .cookie_data
                    .is_null()
            );
            assert!(
                ffi::sapi_globals
                    .request_info
                    .path_translated
                    .is_null()
            );
            assert_eq!(
                std::ptr::addr_of!(
                    ffi::sapi_globals
                        .request_info
                        .argc
                )
                .read(),
                0
            );
            assert!(
                ffi::sapi_globals
                    .request_info
                    .argv
                    .is_null()
            );
        }
    }
}
