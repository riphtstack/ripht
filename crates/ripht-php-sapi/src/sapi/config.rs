//! SAPI identity and PHP startup configuration.
//!
//! [`SapiConfig`] is a builder for the values PHP reads once at module
//! startup: the SAPI name (`php_sapi_name()`), pretty name, `SERVER_SOFTWARE`,
//! module-level INI entries, and `php.ini` discovery behavior. Apply it via
//! [`super::Engine::configure`] before the first explicit
//! [`super::Engine::start`], executor acquisition, or execution. The
//! defaults below are live at module startup.

use std::collections::HashSet;
use std::ffi::{CStr, CString};
use std::num::NonZeroU32;

use thiserror::Error;

use super::SapiError;
use super::compile_transform::{CompileTransform, CompileTransforms};
use super::ffi::{self, zend_function_entry};
use super::native::Function as NativeFunction;
use super::native::Handler as NativeHandler;
use super::native::{OwnedClass, OwnedFunction, php_name_problem};
use super::native_functions;

const DEFAULT_SAPI_NAME: &str = "embed";
const DEFAULT_PRETTY_NAME: &str = "Ripht PHP SAPI";
const DEFAULT_SERVER_SOFTWARE: &str =
    concat!("Ripht/", env!("CARGO_PKG_VERSION"));
pub(super) const DEFAULT_AUTOMATIC_TRACE_NODE_LIMIT: NonZeroU32 =
    NonZeroU32::new(4_096)
        .expect("the automatic trace-node default is non-zero");

const DEFAULT_INI_ENTRIES: &[(&str, &str)] = &[
    ("output_buffering", "0"),
    ("implicit_flush", "0"),
    ("html_errors", "0"),
    ("display_errors", "1"),
    ("log_errors", "1"),
];

const DEFAULT_INI_DEFAULTS: &[(&str, &str)] = &[
    // PHP would otherwise announce its exact patch version on every response
    // through `X-Powered-By`, which the engine passes through untouched. Off by
    // default rather than filtered later: not generating the header costs
    // nothing, and stripping it would mean inspecting every header of every
    // response to undo one the engine asked for.
    ("expose_php", "0"),
    ("variables_order", "EGPCS"),
    ("request_order", "GP"),
];

/// Invalid syntax in a module-level PHP INI directive.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum IniDirectiveError {
    /// The key is empty or contains a character outside ASCII letters,
    /// digits, underscore, dot, and hyphen.
    #[error("php.ini directive key {0:?} is invalid")]
    InvalidKey(String),

    /// The value contains a null byte or a line break.
    #[error("php.ini directive {0:?} contains an invalid value")]
    InvalidValue(String),
}

/// Checks syntax before a directive is serialized into PHP's INI entries.
///
/// This validates only the key and value shape. A host may apply a separate
/// allowlist or extension policy before passing the directive to PHP.
pub fn validate_ini_directive(
    key: &str,
    value: &str,
) -> Result<(), IniDirectiveError> {
    if key.is_empty()
        || !key.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-')
        })
    {
        return Err(IniDirectiveError::InvalidKey(key.to_owned()));
    }

    if value
        .bytes()
        .any(|byte| matches!(byte, b'\0' | b'\n' | b'\r'))
    {
        return Err(IniDirectiveError::InvalidValue(key.to_owned()));
    }

    Ok(())
}

/// SAPI identity and PHP startup configuration.
///
/// Apply before the first start or execution call via
/// [`super::Engine::configure()`]. Everything here is read once at
/// engine startup; INI entries are parsed at the end of module startup
/// and override any discovered `php.ini`. Omitting configuration keeps
/// the defaults below.
///
/// # Default INI entries
///
/// | Entry | Default | Meaning |
/// |---|---|---|
/// | `output_buffering` | `0` | deliver output as PHP writes it (streaming-friendly; raise to buffer) |
/// | `implicit_flush` | `0` | no flush after every write |
/// | `html_errors` | `0` | plain-text error output |
/// | `display_errors` | `1` | errors appear in the response |
/// | `log_errors` | `1` | errors also reach the message log |
///
/// [`ini_entry`](Self::ini_entry) appends to these;
/// [`ini_entries`](Self::ini_entries) replaces the whole set.
///
/// These entries are parsed after php.ini and override it. Defaults sit in
/// the layer below php.ini instead, so php.ini and these entries both
/// override them:
///
/// | Entry | Default | Meaning |
/// |---|---|---|
/// | `expose_php` | `0` | no `X-Powered-By` header naming the PHP version |
/// | `variables_order` | `EGPCS` | populate `$_ENV`, `$_GET`, `$_POST`, `$_COOKIE`, `$_SERVER` |
/// | `request_order` | `GP` | `$_REQUEST` = GET then POST |
/// | `error_reporting` | `E_ALL`, as a number | report everything, inside fibers too; `ini_get` reads the number rather than `""` |
///
/// [`ini_default`](Self::ini_default) appends to the first three;
/// [`ini_defaults`](Self::ini_defaults) replaces them. `error_reporting`
/// stays, below them all.
///
/// # Examples
///
/// ```no_run
/// use ripht_php_sapi::{Engine, SapiConfig};
///
/// Engine::configure(
///     SapiConfig::new()
///         .sapi_name("embed")
///         .ini_entry("memory_limit", "256M")
///         .ignore_php_ini(true),
/// )
/// .expect("configure before first start or execution");
/// ```
///
/// Native function registration lives behind the explicit
/// [`native`](crate::native) boundary rather than this ordinary builder.
///
/// ```compile_fail
/// use ripht_php_sapi::native::Function;
/// use ripht_php_sapi::SapiConfig;
///
/// let functions: &'static [Function] = &[];
/// let _ = SapiConfig::new().native_functions(functions);
/// ```
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct SapiConfig {
    /// Value PHP reports from `php_sapi_name()`. Default: `"embed"`.
    ///
    /// A compatibility contract, not a branding surface. PHP itself branches on
    /// it: `php://stdin`, `stdout` and `stderr` wrap the process descriptors
    /// under `cli` and `micro` and duplicate them under any other name;
    /// `opcache.enable_cli` governs `cli`, `micro` and `phpdbg`;
    /// `display_errors=stderr` reaches stderr only under `cli`, `cgi`, `phpdbg` and `micro`;
    /// PHP looks for `php-<name>.ini`; and scripts read it as `PHP_SAPI`. Ripht
    /// is the embed SAPI. Branding belongs in [`pretty_name`](Self::pretty_name)
    /// and [`server_software`](Self::server_software), not here.
    pub sapi_name: String,
    /// Human-readable engine name (shows in `phpinfo()`).
    pub pretty_name: String,
    /// Default `$_SERVER['SERVER_SOFTWARE']` value.
    pub server_software: String,
    /// Module-level INI entries applied at startup (see the type docs for
    /// the defaults).
    pub ini_entries: Vec<(String, String)>,
    /// INI defaults below php.ini (see the type docs).
    pub ini_defaults: Vec<(String, String)>,
    /// Skip loading any system `php.ini`. Default: `false`.
    pub ignore_php_ini: bool,
    /// Skip `php.ini` lookup in the current working directory. Default:
    /// `true` (CLI-style cwd scanning is surprising for embedded hosts).
    pub ignore_cwd_ini: bool,
    /// Render `phpinfo()` as plain text instead of HTML. Default: `false`.
    pub phpinfo_as_text: bool,
    /// Explicit `php.ini` path or directory, like `PHPRC`.
    pub ini_path: Option<String>,
    /// Path PHP reports as the executable location (`PHP_BINARY`), as given.
    ///
    /// It must name an executable file (on Windows, an existing one), else
    /// `PHP_BINARY` is empty, and PHP looks for `php.ini` beside the file it
    /// resolves to. Unlike stock PHP, symlinks in the reported path are kept:
    /// a `php` symlink to the host stays `php`.
    pub executable_location: Option<String>,
    /// Register the per-function tracer at engine startup. Default: `false`.
    ///
    /// `zend_observer_fcall_register` is legal only from a module MINIT, which
    /// runs inside `php_module_startup`. So this is a boot-time decision and
    /// cannot be reversed without a new process — declining to register is the
    /// only true zero. What is traced *within* a registered engine stays
    /// changeable at runtime, because the engine re-consults the selection on
    /// every request.
    pub function_tracing: bool,
    /// Imports the process environment into web requests' `$_SERVER`.
    pub server_environment: bool,
    /// Start one trace session around every execute call when tracing is
    /// registered. Persistent hosts that own request boundaries can disable
    /// this and use the generic session API from their callbacks. Default:
    /// `true`.
    pub automatic_trace_sessions: bool,
    /// Maximum nodes reserved for each automatic execute-session trace.
    /// Default: `4_096`.
    ///
    /// This applies only to automatic sessions. Persistent hosts retain the
    /// bound they pass to `Call::begin_trace_session_limited`; the callback's
    /// manual convenience call retains the native engine maximum.
    pub automatic_trace_node_limit: NonZeroU32,
    /// Register Ripht's `fastcgi_finish_request()` compatibility function.
    /// Default: `true`.
    ///
    /// Disable this only when a persistent host supplies the same global PHP
    /// function against its own request transport. Ripht cannot finalize a
    /// response owned by an HTTP runtime running inside one long-lived PHP
    /// execution.
    ///
    /// While this is on, a native function of the same name is a collision
    /// and engine startup fails with [`SapiError::NativeFunctionCollision`].
    pub fastcgi_finish_request_compatibility: bool,
    /// Leave `session.upload_progress.enabled` to php.ini. Default: `false`.
    ///
    /// Session upload progress has an unpatched remote-code-execution flaw
    /// (CVE-2026-115560). Until PHP ships its fix the engine sets
    /// `session.upload_progress.enabled=0` after every other startup entry, so
    /// neither php.ini nor [`ini_entries`](Self::ini_entries) re-enables it;
    /// startup fails if the setting is still on afterwards.
    pub session_upload_progress: bool,
    /// Register php-cli's own functions, `dl`, `cli_set_process_title` and
    /// `cli_get_process_title`, and define `PHP_CLI_PROCESS_TITLE` in every
    /// request. Default: `false`.
    ///
    /// The process title needs
    /// [`capture_process_title`](crate::capture_process_title) first;
    /// without it the two title functions warn and fail, as they do in a
    /// php-cli whose platform has no process title.
    pub cli_functions: bool,
    /// Compile every script with extended statement information, which
    /// debuggers and profilers read, as `php -e` does. Default: `false`.
    pub extended_info: bool,
    compile_transforms: CompileTransforms,
    native_functions: Vec<zend_function_entry>,
    owned_functions: Vec<OwnedFunction>,
    owned_classes: Vec<OwnedClass>,
}

impl Default for SapiConfig {
    fn default() -> Self {
        Self {
            sapi_name: DEFAULT_SAPI_NAME.to_owned(),
            pretty_name: DEFAULT_PRETTY_NAME.to_owned(),
            server_software: DEFAULT_SERVER_SOFTWARE.to_owned(),
            ini_entries: DEFAULT_INI_ENTRIES
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            ini_defaults: DEFAULT_INI_DEFAULTS
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            ignore_php_ini: false,
            ignore_cwd_ini: true,
            phpinfo_as_text: false,
            ini_path: None,
            executable_location: None,
            function_tracing: false,
            server_environment: false,
            automatic_trace_sessions: true,
            automatic_trace_node_limit: DEFAULT_AUTOMATIC_TRACE_NODE_LIMIT,
            fastcgi_finish_request_compatibility: true,
            session_upload_progress: false,
            cli_functions: false,
            extended_info: false,
            compile_transforms: CompileTransforms::default(),
            native_functions: Vec::new(),
            owned_functions: Vec::new(),
            owned_classes: Vec::new(),
        }
    }
}

impl SapiConfig {
    /// Starts from the documented defaults.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the `php_sapi_name()` value.
    #[must_use]
    pub fn sapi_name(mut self, name: impl Into<String>) -> Self {
        self.sapi_name = name.into();
        self
    }

    /// Sets the human-readable engine name.
    #[must_use]
    pub fn pretty_name(mut self, name: impl Into<String>) -> Self {
        self.pretty_name = name.into();
        self
    }

    /// Sets the default `SERVER_SOFTWARE` server variable.
    #[must_use]
    pub fn server_software(mut self, software: impl Into<String>) -> Self {
        self.server_software = software.into();
        self
    }

    /// Replaces the entire INI entry set, defaults included.
    #[must_use]
    pub fn ini_entries(mut self, entries: Vec<(String, String)>) -> Self {
        self.ini_entries = entries;
        self
    }

    /// Appends one INI entry after the defaults (later entries win).
    #[must_use]
    pub fn ini_entry(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.ini_entries
            .push((key.into(), value.into()));
        self
    }

    /// Adds an INI default below php.ini: php.ini and the INI entries win over
    /// it. The value is stored as written, as PHP stores a SAPI's defaults:
    /// constant names such as `E_ALL` are not expanded, so `error_reporting`
    /// takes a number here.
    #[must_use]
    pub fn ini_default(
        mut self,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.ini_defaults
            .push((key.into(), value.into()));
        self
    }

    /// Replaces the INI defaults below php.ini.
    #[must_use]
    pub fn ini_defaults(mut self, defaults: Vec<(String, String)>) -> Self {
        self.ini_defaults = defaults;
        self
    }

    /// Skips loading any system `php.ini` when `true`.
    #[must_use]
    pub fn ignore_php_ini(mut self, ignore: bool) -> Self {
        self.ignore_php_ini = ignore;
        self
    }

    /// Skips current-directory `php.ini` scanning when `true` (the default).
    #[must_use]
    pub fn ignore_cwd_ini(mut self, ignore: bool) -> Self {
        self.ignore_cwd_ini = ignore;
        self
    }

    /// Renders `phpinfo()` as plain text when `true`.
    #[must_use]
    pub fn phpinfo_as_text(mut self, enabled: bool) -> Self {
        self.phpinfo_as_text = enabled;
        self
    }

    /// Registers the per-function tracer when the engine starts.
    ///
    /// Must be set before the first explicit [`Engine::start`], executor
    /// acquisition, or execution, because each consumes the module MINIT
    /// registration window inside `php_module_startup`. A process that starts
    /// without it cannot gain it later.
    ///
    /// [`Engine::start`]: crate::Engine::start
    #[must_use]
    pub fn function_tracing(mut self, enabled: bool) -> Self {
        self.function_tracing = enabled;
        self
    }

    /// Imports the process environment into web requests' `$_SERVER`.
    #[must_use]
    pub fn server_environment(mut self, enabled: bool) -> Self {
        self.server_environment = enabled;
        self
    }

    /// Controls whether Ripht wraps each execute call in a trace session.
    ///
    /// Disable this only for a persistent interpreter host that starts and
    /// finishes its own sessions. It does not alter observer registration or
    /// function selection.
    #[must_use]
    pub fn automatic_trace_sessions(mut self, enabled: bool) -> Self {
        self.automatic_trace_sessions = enabled;
        self
    }

    /// Sets the node bound for automatic execute-session traces.
    ///
    /// The value is validated against [`crate::MAX_TRACE_NODES`] before PHP
    /// startup. Manual trace sessions use their own explicit bound.
    #[must_use]
    pub fn automatic_trace_node_limit(mut self, limit: NonZeroU32) -> Self {
        self.automatic_trace_node_limit = limit;
        self
    }

    /// Controls registration of Ripht's `fastcgi_finish_request()` symbol.
    ///
    /// A host that disables it must provide an equivalent global PHP function
    /// before application code runs. This is intended for persistent runtimes
    /// whose per-request response transport lives above the embedded SAPI.
    #[must_use]
    pub fn fastcgi_finish_request_compatibility(
        mut self,
        enabled: bool,
    ) -> Self {
        self.fastcgi_finish_request_compatibility = enabled;
        self
    }

    /// Registers php-cli's own functions; see
    /// [`cli_functions`](Self::cli_functions).
    #[must_use]
    pub fn cli_functions(mut self, enabled: bool) -> Self {
        self.cli_functions = enabled;
        self
    }

    /// Compiles with extended statement information; see
    /// [`extended_info`](Self::extended_info).
    #[must_use]
    pub fn extended_info(mut self, enabled: bool) -> Self {
        self.extended_info = enabled;
        self
    }

    /// Runs `transform` on every PHP file before PHP compiles it.
    ///
    /// Call it once per transform. They run in that order, each on the source
    /// the one before it returned. Without one, PHP's own compiler reads each
    /// file directly.
    #[must_use]
    pub fn compile_transform(
        mut self,
        transform: impl CompileTransform + 'static,
    ) -> Self {
        self.compile_transforms
            .push(transform);
        self
    }

    /// Leaves `session.upload_progress.enabled` to php.ini and the startup
    /// entries; see [`session_upload_progress`](Self::session_upload_progress).
    #[must_use]
    pub fn allow_session_upload_progress(mut self) -> Self {
        self.session_upload_progress = true;
        self
    }

    /// Points PHP at an explicit `php.ini` file or directory.
    #[must_use]
    pub fn ini_path(mut self, path: impl Into<String>) -> Self {
        self.ini_path = Some(path.into());
        self
    }

    /// Sets the path PHP reports as `PHP_BINARY`; see
    /// [`executable_location`](Self::executable_location).
    #[must_use]
    pub fn executable_location(mut self, path: impl Into<String>) -> Self {
        self.executable_location = Some(path.into());
        self
    }

    pub(crate) fn with_native_functions(
        mut self,
        entries: &'static [NativeFunction],
    ) -> Self {
        self.native_functions = entries
            .iter()
            .copied()
            .map(NativeFunction::entry)
            .take_while(|entry| !entry.fname.is_null())
            .collect();
        self
    }

    pub(crate) fn with_owned_functions(
        mut self,
        owned: Vec<OwnedFunction>,
    ) -> Self {
        self.owned_functions = owned;
        self
    }

    pub(crate) fn with_owned_classes(
        mut self,
        classes: Vec<OwnedClass>,
    ) -> Self {
        self.owned_classes = classes;
        self
    }

    /// Validate the configuration and leak its strings to `'static`.
    ///
    /// PHP holds the SAPI module's `name`, `pretty_name`, `ini_entries`,
    /// `php_ini_path_override`, and `executable_location` pointers for the
    /// lifetime of the process, so the resolved buffers are intentionally
    /// leaked (`Box::leak`) rather than owned. Call this exactly once, from the
    /// one-time engine init in [`super::Engine`]; repeated calls leak
    /// additional memory.
    pub(crate) fn resolve(self) -> Result<ResolvedConfig, SapiError> {
        fn leak_null_terminated(s: String) -> &'static [u8] {
            let mut bytes = s.into_bytes();
            bytes.push(0);
            Box::leak(bytes.into_boxed_slice())
        }

        if self
            .automatic_trace_node_limit
            .get()
            > crate::execution::MAX_TRACE_NODES
        {
            return Err(SapiError::AutomaticTraceNodeLimitExceedsMaximum {
                requested: self
                    .automatic_trace_node_limit
                    .get(),
                maximum: crate::execution::MAX_TRACE_NODES,
            });
        }

        if self.sapi_name.contains('\0') {
            return Err(SapiError::InvalidSapiName(self.sapi_name));
        }

        if self
            .pretty_name
            .contains('\0')
        {
            return Err(SapiError::InvalidPrettyName(self.pretty_name));
        }

        if self
            .server_software
            .contains('\0')
        {
            return Err(SapiError::InvalidServerSoftware(self.server_software));
        }

        for (key, value) in self
            .ini_entries
            .iter()
            .chain(&self.ini_defaults)
        {
            if key.contains('\0') {
                return Err(SapiError::InvalidIniKey);
            }
            if value.contains('\0') {
                return Err(SapiError::InvalidIniValue);
            }

            validate_ini_directive(key, value)?;
        }
        let ini_defaults: &'static [(CString, CString)] = Box::leak(
            self.ini_defaults
                .iter()
                .map(|(key, value)| {
                    (
                        CString::new(key.as_str())
                            .expect("checked for NUL above"),
                        CString::new(value.as_str())
                            .expect("checked for NUL above"),
                    )
                })
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );

        let ini_path = match self.ini_path {
            Some(path) => {
                let cstring = CString::new(path)
                    .map_err(|_| SapiError::InvalidIniPath)?;
                Some(cstring)
            }
            None => None,
        };

        let executable_location = match self.executable_location {
            Some(path) => {
                let cstring = CString::new(path)
                    .map_err(|_| SapiError::InvalidExecutableLocation)?;
                Some(cstring)
            }
            None => None,
        };

        let mut native_entries = if self.fastcgi_finish_request_compatibility {
            native_functions::entries()
                .iter()
                .copied()
                .take_while(|entry| !entry.fname.is_null())
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        if self.cli_functions {
            native_entries.extend(
                native_functions::cli_entries()
                    .iter()
                    .copied()
                    .take_while(|entry| !entry.fname.is_null()),
            );
        }
        // Every raw native registers behind the C trampoline, which re-raises
        // a fatal error once the Rust handler has returned.
        // SAFETY: returns the address of a C function; no state is read.
        let trampoline = unsafe { ffi::ripht_raw_trampoline_handler() };
        let mut raw_functions = Vec::with_capacity(self.native_functions.len());
        for mut entry in self.native_functions {
            if let Some(handler) = entry.handler {
                // SAFETY: `NativeFunction::entry`'s constructor requires a
                // process-lifetime nul-terminated name, and `with_native_functions`
                // stops before the first null one.
                raw_functions
                    .push((unsafe { CStr::from_ptr(entry.fname) }, handler));
                entry.handler = trampoline;
            }
            native_entries.push(entry);
        }
        native_entries.extend(
            self.owned_functions
                .iter()
                .map(|owned| owned.function().entry()),
        );
        reject_invalid_native_names(&native_entries)?;
        native_entries.push(zend_function_entry::end());

        let sapi_name = leak_null_terminated(self.sapi_name);
        let pretty_name = leak_null_terminated(self.pretty_name);
        let server_software: &'static str = Box::leak(
            self.server_software
                .into_boxed_str(),
        );

        let mut ini_blob = String::new();
        for (key, value) in &self.ini_entries {
            ini_blob.push_str(key);
            ini_blob.push('=');
            ini_blob.push_str(value);
            ini_blob.push('\n');
        }
        // Last, so it wins over every entry above; PHP parses these after php.ini.
        if !self.session_upload_progress {
            ini_blob.push_str("session.upload_progress.enabled=0\n");
        }
        let ini_entries = leak_null_terminated(ini_blob);

        let ini_path = ini_path
            .map(|path| Box::leak(path.into_boxed_c_str()) as &'static CStr);
        let executable_location = executable_location
            .map(|path| Box::leak(path.into_boxed_c_str()) as &'static CStr);

        let native_functions = Box::leak(native_entries.into_boxed_slice());
        let raw_functions = Box::leak(raw_functions.into_boxed_slice());
        // PHP reads each closure's address from a reserved slot on every call.
        let owned_functions = Box::leak(
            self.owned_functions
                .into_boxed_slice(),
        );
        let owned_classes = Box::leak(
            self.owned_classes
                .into_boxed_slice(),
        );

        Ok(ResolvedConfig {
            sapi_name,
            pretty_name,
            server_software,
            ini_entries,
            ini_defaults,
            session_upload_progress: self.session_upload_progress,
            cli_functions: self.cli_functions,
            extended_info: self.extended_info,
            compile_transform_identity: self
                .compile_transforms
                .identity(),
            compile_transforms: self.compile_transforms,
            ignore_php_ini: self.ignore_php_ini,
            ignore_cwd_ini: self.ignore_cwd_ini,
            phpinfo_as_text: self.phpinfo_as_text,
            ini_path,
            executable_location,
            function_tracing: self.function_tracing,
            server_environment: self.server_environment,
            automatic_trace_sessions: self.automatic_trace_sessions,
            automatic_trace_node_limit: self.automatic_trace_node_limit,
            native_functions,
            raw_functions,
            owned_functions,
            owned_classes,
        })
    }
}

impl ResolvedConfig {
    /// Raw and owned natives find their handlers through one reserved slot.
    pub(crate) fn wants_native_slot(&self) -> bool {
        !self.raw_functions.is_empty()
            || !super::native::raw_methods().is_empty()
            || !self
                .owned_functions
                .is_empty()
            || !self.owned_classes.is_empty()
    }
}

/// Refuses a name a PHP script could not declare, and two entries that PHP would key
/// under the same function name.
///
/// PHP lowercases ASCII when it keys `CG(function_table)`, so `Foo` and `foo`
/// collide. `zend_register_functions` answers a collision by unregistering
/// every function already added from the same table and returning `FAILURE`,
/// which `php_module_startup` discards; catching it here keeps that silent
/// loss from ever reaching the engine. Collisions with names PHP or another
/// extension registers cannot be known until startup, where
/// [`super::Engine`] verifies the table instead.
fn reject_invalid_native_names(
    entries: &[zend_function_entry],
) -> Result<(), SapiError> {
    let mut seen = HashSet::with_capacity(entries.len());

    for entry in entries {
        // SAFETY: every entry comes from `native_functions::entries` or
        // `native_functions::cli_entries`, whose names are nul-terminated
        // literals, from `NativeFunction::entry`, whose constructor requires a
        // process-lifetime nul-terminated name, or from an `OwnedFunction`,
        // built from a `&'static CStr`. The C tables are copied up to their
        // first null name, so `fname` is non-null.
        let name = unsafe { CStr::from_ptr(entry.fname) };

        if let Some(reason) = php_name_problem(name.to_bytes()) {
            return Err(SapiError::InvalidNativeFunction {
                name: name
                    .to_string_lossy()
                    .into_owned(),
                reason,
            });
        }

        if !seen.insert(
            name.to_bytes()
                .to_ascii_lowercase(),
        ) {
            return Err(SapiError::NativeFunctionCollision {
                name: name
                    .to_string_lossy()
                    .into_owned(),
            });
        }
    }

    Ok(())
}

/// Process-lifetime C-compatible pointers for the SAPI module struct.
/// Created via [`SapiConfig::resolve`] and stored in a `OnceLock`.
pub(crate) struct ResolvedConfig {
    pub server_environment: bool,
    pub sapi_name: &'static [u8],
    pub pretty_name: &'static [u8],
    pub server_software: &'static str,
    pub ini_entries: &'static [u8],
    pub ini_defaults: &'static [(CString, CString)],
    pub session_upload_progress: bool,
    pub cli_functions: bool,
    pub extended_info: bool,
    pub compile_transforms: CompileTransforms,
    pub compile_transform_identity: Option<String>,
    pub ignore_php_ini: bool,
    pub ignore_cwd_ini: bool,
    pub phpinfo_as_text: bool,
    pub ini_path: Option<&'static CStr>,
    pub executable_location: Option<&'static CStr>,
    pub function_tracing: bool,
    pub automatic_trace_sessions: bool,
    pub automatic_trace_node_limit: NonZeroU32,
    pub native_functions: &'static [zend_function_entry],
    /// Each raw native's name and the Rust handler its trampoline calls.
    pub raw_functions: &'static [(&'static CStr, NativeHandler)],
    pub owned_functions: &'static [OwnedFunction],
    pub owned_classes: &'static [OwnedClass],
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;
    use std::os::raw::c_void;

    use super::super::native::ReturnValue;

    unsafe extern "C" fn fake_handler(
        _execute_data: *mut c_void,
        _return_value: *mut ReturnValue,
    ) {
    }

    #[test]
    fn directive_syntax_accepts_exact_key_alphabet_and_single_line_values() {
        assert_eq!(
            validate_ini_directive(
                "opcache.jit-buffer_size_1",
                "quoted = value; $x"
            ),
            Ok(())
        );
    }

    #[test]
    fn directive_syntax_rejects_invalid_keys_and_multiline_values() {
        for key in ["", "x=y", "x y", "é", "x\n"] {
            assert_eq!(
                validate_ini_directive(key, "value"),
                Err(IniDirectiveError::InvalidKey(key.to_owned()))
            );
        }

        for value in ["a\0b", "a\nb", "a\rb"] {
            assert_eq!(
                validate_ini_directive("memory_limit", value),
                Err(IniDirectiveError::InvalidValue("memory_limit".to_owned()))
            );
        }
    }

    #[test]
    fn resolve_rejects_directive_syntax_before_php_startup() {
        assert!(matches!(
            SapiConfig::new()
                .ini_entry("bad=key", "1")
                .resolve(),
            Err(SapiError::InvalidIniDirective(
                IniDirectiveError::InvalidKey(key)
            )) if key == "bad=key"
        ));
        assert!(matches!(
            SapiConfig::new()
                .ini_entry("valid.key", "a\nb")
                .resolve(),
            Err(SapiError::InvalidIniDirective(
                IniDirectiveError::InvalidValue(key)
            )) if key == "valid.key"
        ));
    }

    #[test]
    fn resolve_preserves_null_error_precedence_and_messages() {
        let key_error = SapiConfig::new()
            .ini_entry("bad\0key", "bad\0value")
            .resolve()
            .err()
            .expect("null key should fail");
        assert!(matches!(key_error, SapiError::InvalidIniKey));
        assert_eq!(key_error.to_string(), "INI key contains null byte");

        let value_error = SapiConfig::new()
            .ini_entry("valid.key", "bad\0value")
            .resolve()
            .err()
            .expect("null value should fail");
        assert!(matches!(value_error, SapiError::InvalidIniValue));
        assert_eq!(value_error.to_string(), "INI value contains null byte");

        let value_error = SapiConfig::new()
            .ini_entry("bad=key", "bad\0value")
            .resolve()
            .err()
            .expect("existing null value error takes precedence");
        assert!(matches!(value_error, SapiError::InvalidIniValue));
    }

    #[test]
    fn default_sapi_name() {
        let sapi_name = SapiConfig::default().sapi_name;

        assert_eq!(sapi_name, "embed");
    }

    #[test]
    fn default_pretty_name() {
        assert_eq!(SapiConfig::default().pretty_name, "Ripht PHP SAPI");
    }

    #[test]
    fn default_server_software_prefix() {
        assert!(
            SapiConfig::default()
                .server_software
                .starts_with("Ripht/")
        );
    }

    #[test]
    fn default_ini_entries_count() {
        assert_eq!(
            SapiConfig::default()
                .ini_entries
                .len(),
            5
        );
        assert_eq!(
            SapiConfig::default()
                .ini_defaults
                .len(),
            3
        );
    }

    /// PHP does not announce its patch version on every response.
    ///
    /// A count alone would not say which entry moved, and this one is the
    /// difference between a response that names the PHP build and one that
    /// does not.
    #[test]
    fn php_version_is_not_exposed_by_default() {
        let exposed = SapiConfig::default()
            .ini_defaults
            .into_iter()
            .find(|(key, _)| key == "expose_php");

        assert_eq!(exposed, Some(("expose_php".to_string(), "0".to_string())));
    }

    #[test]
    fn default_ini_contains_variables_order_below_php_ini() {
        let config = SapiConfig::default();
        assert!(
            config
                .ini_defaults
                .contains(&("variables_order".to_owned(), "EGPCS".to_owned()))
        );
        assert!(
            !config
                .ini_entries
                .iter()
                .any(|(key, _)| key == "variables_order")
        );
    }

    #[test]
    fn ini_default_appends_and_ini_defaults_replace() {
        let config = SapiConfig::new().ini_default("precision", "5");
        assert_eq!(
            config.ini_defaults.last(),
            Some(&("precision".to_owned(), "5".to_owned()))
        );
        assert!(
            SapiConfig::new()
                .ini_defaults(Vec::new())
                .ini_defaults
                .is_empty()
        );
        assert!(matches!(
            SapiConfig::new()
                .ini_default("bad\0key", "1")
                .resolve(),
            Err(SapiError::InvalidIniKey)
        ));
    }

    #[test]
    fn default_ignore_flags() {
        let config = SapiConfig::default();
        assert!(!config.ignore_php_ini);
        assert!(config.ignore_cwd_ini);
        assert!(!config.phpinfo_as_text);
        assert!(
            !config.function_tracing,
            "function tracing must default off: registering costs an unresolved \
             amount per request, and a boot-time decision cannot be walked back"
        );
        assert!(config.automatic_trace_sessions);
        assert_eq!(
            config
                .automatic_trace_node_limit
                .get(),
            4_096
        );
    }

    #[test]
    fn builder_chaining() {
        let config = SapiConfig::new()
            .sapi_name("cli")
            .pretty_name("Test SAPI")
            .server_software("Test/1.0")
            .ignore_php_ini(true)
            .ignore_cwd_ini(false)
            .phpinfo_as_text(true)
            .function_tracing(true)
            .automatic_trace_sessions(false)
            .automatic_trace_node_limit(
                NonZeroU32::new(73).expect("test limit is non-zero"),
            )
            .ini_path("/etc/php.ini")
            .executable_location("/usr/bin/php");

        assert_eq!(config.sapi_name, "cli");
        assert_eq!(config.pretty_name, "Test SAPI");
        assert_eq!(config.server_software, "Test/1.0");
        assert!(config.ignore_php_ini);
        assert!(!config.ignore_cwd_ini);
        assert!(config.phpinfo_as_text);
        assert!(config.function_tracing);
        assert!(!config.automatic_trace_sessions);
        assert_eq!(
            config
                .automatic_trace_node_limit
                .get(),
            73
        );
        assert_eq!(config.ini_path.as_deref(), Some("/etc/php.ini"));
        assert_eq!(
            config
                .executable_location
                .as_deref(),
            Some("/usr/bin/php")
        );
    }

    #[test]
    fn ini_entry_appends() {
        let config = SapiConfig::new().ini_entry("custom_key", "custom_value");
        assert_eq!(config.ini_entries.len(), 6);
        assert_eq!(
            config
                .ini_entries
                .last()
                .unwrap(),
            &("custom_key".to_owned(), "custom_value".to_owned())
        );
    }

    #[test]
    fn ini_entries_replaces_all() {
        let config = SapiConfig::new()
            .ini_entries(vec![("only".to_owned(), "one".to_owned())]);
        assert_eq!(config.ini_entries.len(), 1);
    }

    #[test]
    fn resolve_null_terminates_sapi_name() {
        let resolved = SapiConfig::new()
            .sapi_name("test")
            .resolve()
            .unwrap();
        assert_eq!(resolved.sapi_name, b"test\0");
    }

    #[test]
    fn resolve_null_terminates_pretty_name() {
        let resolved = SapiConfig::new()
            .pretty_name("My SAPI")
            .resolve()
            .unwrap();
        assert_eq!(resolved.pretty_name, b"My SAPI\0");
    }

    #[test]
    fn resolve_ini_blob_format() {
        let resolved = SapiConfig::new()
            .ini_entries(vec![
                ("key1".to_owned(), "val1".to_owned()),
                ("key2".to_owned(), "val2".to_owned()),
            ])
            .resolve()
            .unwrap();
        assert_eq!(
            resolved.ini_entries,
            b"key1=val1\nkey2=val2\nsession.upload_progress.enabled=0\n\0"
        );
    }

    #[test]
    fn resolve_empty_ini_blob() {
        let resolved = SapiConfig::new()
            .ini_entries(vec![])
            .resolve()
            .unwrap();
        assert_eq!(
            resolved.ini_entries,
            b"session.upload_progress.enabled=0\n\0"
        );
    }

    #[test]
    fn session_upload_progress_is_off_unless_the_host_allows_it() {
        let blob = |config: SapiConfig| {
            config
                .resolve()
                .unwrap()
                .ini_entries
        };
        let replaced = || {
            SapiConfig::new().ini_entries(vec![(
                "session.upload_progress.enabled".to_owned(),
                "1".to_owned(),
            )])
        };

        assert!(
            blob(replaced())
                .ends_with(b"session.upload_progress.enabled=0\n\0")
        );
        assert_eq!(
            blob(replaced().allow_session_upload_progress()),
            b"session.upload_progress.enabled=1\n\0"
        );
    }

    #[test]
    fn resolve_rejects_null_in_sapi_name() {
        let result = SapiConfig::new()
            .sapi_name("te\0st")
            .resolve();
        assert!(matches!(result, Err(SapiError::InvalidSapiName(_))));
    }

    #[test]
    fn resolve_rejects_null_in_pretty_name() {
        let result = SapiConfig::new()
            .pretty_name("My\0SAPI")
            .resolve();
        assert!(matches!(result, Err(SapiError::InvalidPrettyName(_))));
    }

    #[test]
    fn resolve_rejects_null_in_server_software() {
        let result = SapiConfig::new()
            .server_software("Bad\0/1.0")
            .resolve();
        assert!(matches!(result, Err(SapiError::InvalidServerSoftware(_))));
    }

    #[test]
    fn resolve_rejects_null_in_ini_key() {
        let result = SapiConfig::new()
            .ini_entries(vec![("ke\0y".to_owned(), "val".to_owned())])
            .resolve();
        assert!(matches!(result, Err(SapiError::InvalidIniKey)));
    }

    #[test]
    fn resolve_rejects_null_in_ini_value() {
        let result = SapiConfig::new()
            .ini_entries(vec![("key".to_owned(), "va\0l".to_owned())])
            .resolve();
        assert!(matches!(result, Err(SapiError::InvalidIniValue)));
    }

    #[test]
    fn resolve_rejects_null_in_ini_path() {
        let result = SapiConfig::new()
            .ini_path("/etc/ph\0p.ini")
            .resolve();
        assert!(matches!(result, Err(SapiError::InvalidIniPath)));
    }

    #[test]
    fn resolve_rejects_null_in_executable_location() {
        let result = SapiConfig::new()
            .executable_location("/usr/bin/ph\0p")
            .resolve();
        assert!(matches!(result, Err(SapiError::InvalidExecutableLocation)));
    }

    #[test]
    fn resolve_ini_path_produces_valid_cstr() {
        let resolved = SapiConfig::new()
            .ini_path("/etc/php.ini")
            .resolve()
            .unwrap();
        let cstr = resolved.ini_path.unwrap();
        assert_eq!(cstr.to_str().unwrap(), "/etc/php.ini");
    }

    #[test]
    fn resolve_executable_location_produces_valid_cstr() {
        let resolved = SapiConfig::new()
            .executable_location("/usr/bin/php")
            .resolve()
            .unwrap();
        let cstr = resolved
            .executable_location
            .unwrap();
        assert_eq!(cstr.to_str().unwrap(), "/usr/bin/php");
    }

    #[test]
    fn resolve_carries_the_documented_defaults() {
        let resolved = SapiConfig::default()
            .resolve()
            .unwrap();
        assert_eq!(resolved.sapi_name, b"embed\0");
        assert!(matches!(
            resolved.sapi_name,
            b"cli\0" | b"phpdbg\0" | b"embed\0" | b"micro\0"
        ));
        assert_eq!(resolved.pretty_name, b"Ripht PHP SAPI\0");
        assert!(
            resolved
                .server_software
                .starts_with("Ripht/")
        );
        assert!(!resolved.ignore_php_ini);
        assert!(resolved.ignore_cwd_ini);
        assert!(resolved.ini_path.is_none());
        assert!(
            resolved
                .executable_location
                .is_none()
        );
        assert_eq!(
            resolved
                .automatic_trace_node_limit
                .get(),
            4_096
        );

        let ini = std::str::from_utf8(
            &resolved.ini_entries[..resolved.ini_entries.len() - 1],
        )
        .unwrap();
        assert!(!ini.contains("variables_order"));
        assert!(ini.contains("log_errors=1"));
        assert!(
            resolved
                .ini_defaults
                .iter()
                .any(|(key, value)| key.as_bytes() == b"variables_order"
                    && value.as_bytes() == b"EGPCS")
        );
    }

    #[test]
    fn resolve_rejects_automatic_trace_limit_above_native_maximum() {
        let requested = NonZeroU32::new(crate::MAX_TRACE_NODES + 1)
            .expect("the native ceiling has test headroom");
        let result = SapiConfig::new()
            .automatic_trace_node_limit(requested)
            .resolve();

        assert!(matches!(
            result,
            Err(SapiError::AutomaticTraceNodeLimitExceedsMaximum {
                requested: value,
                maximum: crate::MAX_TRACE_NODES,
            }) if value == requested.get()
        ));
    }

    #[test]
    fn resolve_appends_custom_native_functions_before_terminator() {
        static CUSTOM: [NativeFunction; 1] = [
            // SAFETY: the function name is static, this test does not execute the
            // handler, and the null arginfo pointer is only used to verify table wiring.
            unsafe {
                NativeFunction::new_unchecked(
                    c"ripht_test_native".as_ptr(),
                    fake_handler,
                    std::ptr::null(),
                    0,
                )
            },
        ];

        let resolved = SapiConfig::new()
            .with_native_functions(&CUSTOM)
            .resolve()
            .unwrap();

        let names = resolved
            .native_functions
            .iter()
            .take_while(|entry| !entry.fname.is_null())
            .map(|entry| {
                unsafe { CStr::from_ptr(entry.fname) }
                    .to_string_lossy()
                    .into_owned()
            })
            .collect::<Vec<_>>();

        assert_eq!(names, vec!["fastcgi_finish_request", "ripht_test_native"]);
        assert!(
            resolved
                .native_functions
                .last()
                .unwrap()
                .fname
                .is_null()
        );
    }

    /// A static native table with one entry per name, for the collision tests
    /// below.
    macro_rules! table_named {
        ($($name:literal),+ $(,)?) => {{
            static TABLE: &[NativeFunction] = &[$(
                // SAFETY: the function name is static, this test does not
                // execute the handler, and the null arginfo pointer is never
                // read.
                unsafe {
                    NativeFunction::new_unchecked(
                        $name.as_ptr(),
                        fake_handler,
                        std::ptr::null(),
                        0,
                    )
                }
            ),+];

            TABLE
        }};
    }

    fn collision_name(result: Result<ResolvedConfig, SapiError>) -> String {
        match result {
            Err(SapiError::NativeFunctionCollision { name }) => name,
            Err(other) => panic!("unexpected error: {other}"),
            Ok(_) => panic!("the table must be refused"),
        }
    }

    #[test]
    fn resolve_rejects_a_duplicate_native_function_name() {
        let table =
            table_named!(c"ripht_twice", c"ripht_other", c"ripht_twice");

        let name = collision_name(
            SapiConfig::new()
                .with_native_functions(table)
                .resolve(),
        );

        assert_eq!(name, "ripht_twice");
    }

    #[test]
    fn resolve_rejects_a_name_php_could_not_declare() {
        let table = table_named!(c"ripht_first", c"Acme\\");

        let result = SapiConfig::new()
            .with_native_functions(table)
            .resolve();

        assert!(matches!(
            result,
            Err(SapiError::InvalidNativeFunction { name, .. }) if name == "Acme\\"
        ));
    }

    #[test]
    fn resolve_rejects_names_that_differ_only_in_ascii_case() {
        let table = table_named!(c"Ripht_Case", c"ripht_case");

        let name = collision_name(
            SapiConfig::new()
                .with_native_functions(table)
                .resolve(),
        );

        assert_eq!(name, "ripht_case");
    }

    #[test]
    fn resolve_rejects_a_host_fastcgi_finish_request_while_ripht_registers_it()
    {
        let table = table_named!(c"Fastcgi_Finish_Request");

        let name = collision_name(
            SapiConfig::new()
                .with_native_functions(table)
                .resolve(),
        );

        assert_eq!(name, "Fastcgi_Finish_Request");
    }

    #[test]
    fn resolve_accepts_a_host_fastcgi_finish_request_when_ripht_stands_down() {
        let table = table_named!(c"fastcgi_finish_request");

        let resolved = SapiConfig::new()
            .fastcgi_finish_request_compatibility(false)
            .with_native_functions(table)
            .resolve()
            .unwrap();

        assert_eq!(
            resolved
                .native_functions
                .len(),
            2
        );
    }

    #[test]
    fn resolve_accepts_distinct_native_function_names() {
        let table = table_named!(c"ripht_first", c"ripht_second");

        let resolved = SapiConfig::new()
            .with_native_functions(table)
            .resolve()
            .unwrap();

        assert_eq!(
            resolved
                .native_functions
                .len(),
            4
        );
    }

    #[test]
    fn resolve_can_leave_fastcgi_finish_request_to_the_host() {
        let resolved = SapiConfig::new()
            .fastcgi_finish_request_compatibility(false)
            .resolve()
            .unwrap();

        assert_eq!(
            resolved
                .native_functions
                .len(),
            1
        );
        assert!(
            resolved.native_functions[0]
                .fname
                .is_null()
        );
    }
    #[test]
    fn resolve_registers_php_clis_functions_only_when_asked() {
        let names = |config: SapiConfig, cli_functions: bool| {
            let resolved = config.resolve().unwrap();
            assert_eq!(resolved.cli_functions, cli_functions);
            resolved
                .native_functions
                .iter()
                .take_while(|entry| !entry.fname.is_null())
                // SAFETY: each name is a nul-terminated C literal.
                .map(|entry| unsafe { CStr::from_ptr(entry.fname) }.to_owned())
                .collect::<Vec<_>>()
        };

        assert_eq!(
            names(SapiConfig::new(), false),
            [c"fastcgi_finish_request"]
        );
        assert_eq!(
            names(
                SapiConfig::new()
                    .fastcgi_finish_request_compatibility(false)
                    .cli_functions(true),
                true
            ),
            [c"dl", c"cli_set_process_title", c"cli_get_process_title"]
        );
    }

    #[test]
    fn resolve_rejects_a_host_dl_while_php_clis_functions_are_on() {
        let table = table_named!(c"DL");

        let name = collision_name(
            SapiConfig::new()
                .cli_functions(true)
                .with_native_functions(table)
                .resolve(),
        );

        assert_eq!(name, "DL");
    }
}
