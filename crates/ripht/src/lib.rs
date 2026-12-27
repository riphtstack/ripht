#![warn(missing_docs)]

//! Run and serve PHP applications directly from Rust.
//!
//! Ripht links PHP's embed SAPI (`8.4`, `8.5`, or `8.6`) statically into your
//! Rust executable. You can run PHP requests and console commands in-process,
//! serve a Composer application over HTTP with a pool of worker processes,
//! expose Rust functions and classes directly to PHP with PHP's own type
//! checking, or index PHP source files without linking PHP at all.
//!
//! # Quickstart
//!
//! Install the `ripht` CLI to select a prebuilt static PHP runtime for Cargo:
//!
//! ```sh
//! # macOS and Linux
//! curl -fsSL https://github.com/riphtstack/ripht/releases/latest/download/install.sh | sh
//!
//! # Windows (PowerShell)
//! irm https://github.com/riphtstack/ripht/releases/latest/download/install.ps1 | iex
//! ```
//!
//! Then add `ripht` to your Cargo project with the features you need:
//!
//! ```sh
//! cargo add ripht --features serve,native-functions
//! ```
//!
//! ## Call PHP in-process
//!
//! Discover a Composer project and send a request directly to its front
//! controller (`public/index.php` by default) with no socket or FastCGI hop:
//!
//! ```rust,no_run
//! # #[cfg(all(feature = "app", feature = "run"))]
//! # fn main() -> ripht::Result<()> {
//! use ripht::App;
//!
//! let app = App::discover("hello")?;
//! let response = app
//!     .get("/hello?name=Rust")
//!     .header("Accept", "application/json")
//!     .send()?;
//!
//! println!("{} {}", response.status(), response.text());
//! # Ok(())
//! # }
//! # #[cfg(not(all(feature = "app", feature = "run")))]
//! # fn main() {}
//! ```
//!
//! ## Serve a PHP application over HTTP
//!
//! Start an HTTP server backed by a pool of PHP worker processes (requires the
//! `serve` feature):
//!
//! ```rust,no_run
//! # #[cfg(feature = "serve")]
//! # fn main() -> ripht::Result<()> {
//! use ripht::App;
//!
//! App::discover("hello")?
//!     .load_config()?
//!     .serve("127.0.0.1:8747")
//!     .workers(4)
//!     .run()
//! # }
//! # #[cfg(not(feature = "serve"))]
//! # fn main() {}
//! ```
//!
//! ## Expose a Rust function to PHP
//!
//! Register a typed Rust closure so PHP can call it like any built-in function,
//! with PHP checking parameter types under the caller's `strict_types`
//! (requires the `native-functions` feature):
//!
//! ```rust,no_run
//! # #[cfg(all(feature = "app", feature = "native-functions"))]
//! # fn main() -> ripht::Result<()> {
//! use ripht::{App, PhpException, PhpFunction};
//!
//! let slugify = PhpFunction::new("slugify", ["text"], |text: &str| {
//!     if text.trim().is_empty() {
//!         return Err(PhpException::argument_value(1, "must not be empty"));
//!     }
//!     Ok(text
//!         .split_whitespace()
//!         .collect::<Vec<_>>()
//!         .join("-")
//!         .to_lowercase())
//! })?;
//!
//! let app = App::discover("hello")?.function(slugify)?;
//! let response = app.get("/hello?title=Hello+World").send()?;
//! println!("{}", response.text());
//! # Ok(())
//! # }
//! # #[cfg(not(all(feature = "app", feature = "native-functions")))]
//! # fn main() {}
//! ```
//!
//! # Feature flags
//!
//! Pick only the capabilities your program uses. Source-analysis tools can turn
//! default features off and enable `app` + `ast` to compile without linking PHP
//! at all.
//!
//! | Feature | Enables | Notes |
//! |---|---|---|
//! | `default` | `app`, `ast`, `env`, `run`, `runtime` | In-process PHP execution, Composer discovery, `ripht.toml`, env vars, and AST indexing. |
//! | `app` | `env` | `App` discovery, `ripht.toml` loading, and project metadata. |
//! | `ast` | — | PHP source parser and project index (`SourceEngine`, `ast`). Links no PHP. |
//! | `env` | — | Source-tracked `EnvVars` and `.env` loading. Links no PHP. |
//! | `run` | — | Static PHP engine (`Engine`), in-process web/CLI requests, PHP CLI parsing (`Command`), and function tracing. |
//! | `runtime` | — | PHP runtime identity, extension records, and license manifests. |
//! | `serve` | `app`, `run`, `runtime`, `process`, `runtime-bundle`, `extension` | Multi-process HTTP server (`App::serve`, `AppServer`), worker pools, static files, Tower service, and held SSE streams. |
//! | `native-functions` | `run`, `extension`, `process` | Typed `PhpFunction` / `PhpClass` / `PhpNamespace` closures (with `app`), `PhpValue`, `PhpException`, and the `ripht_*` runtime floor. |
//! | `transform` | `app`, `run` | Edits to PHP files as PHP compiles them (`App::transform`). |
//! | `build` | `runtime` | An app inside your executable (`embed_app`), static PHP build recipes, build locks, build store, and application bundles. macOS and Linux only. |
//! | `terminal` | — | Raw terminal input, key/mouse events, and automatic terminal restoration. |
//! | `watch` | — | Filesystem observation, change batching, and hot worker reload triggers. |
//! | `full` | All public features | Used for `docs.rs` builds. |
//!
//! Additional lower-level features (`process`, `extension`, `runtime-bundle`,
//! `build-contract`) are enabled automatically by the features above and can be
//! selected individually when composing [`advanced`] APIs.
//!
//! # How it works
//!
//! - **Static PHP inside your executable**: Ripht links PHP's embed SAPI
//!   (`libphp.a`, built via `static-php-cli` for PHP 8.4, 8.5, or 8.6) into
//!   your binary. Your deployed executable carries PHP and its compiled-in
//!   extensions and needs no system PHP installation. In-process requests call
//!   PHP directly with no socket or FastCGI layer.
//! - **One request per process (non-ZTS)**: Ripht links non-thread-safe PHP,
//!   which avoids per-thread global lookup overhead and allows one active PHP
//!   request per process at a time. A second thread calling in while PHP is
//!   busy receives `Error::ConcurrentEntry` (so integration tests that run PHP
//!   in-process should run with `cargo test -- --test-threads=1`).
//! - **Multi-process worker pool with shared OPcache**: Serving an app runs a
//!   pool of worker processes, similar to PHP-FPM. By default on macOS and
//!   Linux (`ProcessModel::Fork`), `AppServer::run` re-executes your binary
//!   once with a marker environment variable to configure PHP (with your INI
//!   entries, Rust functions, and extensions), starts OPcache, and forks the
//!   worker pool from that process so workers share compiled scripts. Under
//!   `ProcessModel::Exec`, each worker starts PHP independently; on Windows,
//!   workers start PHP independently and share one OPcache per server.
//! - **Crash isolation and panic safety**: A crash in PHP or a C extension ends
//!   only the process it occurs in; when serving, the host replaces the crashed
//!   worker while the remaining workers keep handling traffic. Rust panics
//!   never unwind across the C/PHP boundary: a panicking Rust function becomes
//!   a thrown PHP `Error`, and a panic inside a Ripht callback is captured in
//!   `ExecutionResult::callback_panics()`.
//!
//! # Platform support and current limits
//!
//! Ripht supports macOS, Linux, and Windows (`x86_64`), with a few boundaries
//! to plan around:
//!
//! - **No WebSocket upgrade pass-through**: The HTTP server does not proxy
//!   WebSocket upgrades from PHP. Use server-sent events with `HeldStreams` for
//!   server-to-browser push without tying up workers, or duplex channels for
//!   PHP-to-Rust messaging inside a worker.
//! - **No built-in TLS certificate management**: Supply a TLS `Acceptor` over
//!   your own listener, or terminate TLS at a reverse proxy in front of Ripht.
//! - **Fixed worker pool size**: Configure `.workers(n)` for peak load and
//!   recycle workers with `max_requests`; dynamic pool autoscaling is not
//!   built in.
//! - **Restart for Rust or startup-INI changes**: Rolling workers via `SIGHUP`
//!   (or `ServerControl::roll_workers`) re-reads changed PHP files and
//!   `php.ini`. Updating Rust code, `App::php_ini`, or `[php.ini]` in
//!   `ripht.toml` requires restarting the server (`SIGTERM` drains in-flight
//!   requests first).
//! - **No app inside the binary on Windows**: On macOS and Linux,
//!   `ripht::build::embed_app` packs the PHP app into your executable and
//!   `App::embedded` opens it. On Windows, ship the app directory beside it.
//! - **In-process deadlines check on output**: A served request timeout stops
//!   and replaces the worker mid-execution; in-process `ExecutionOptions`
//!   deadlines are checked when PHP writes output.
//! - **Proxy headers**: Behind a reverse proxy, `REMOTE_ADDR` is the proxy's
//!   address and `HTTPS` is off unless your PHP application's trusted-proxy
//!   settings handle forwarded headers.
//! - **Source index scope**: The `ast` index reports parse errors and syntactic
//!   declarations/references only, not full static type checking. Project
//!   indexing (`App::index`) runs on macOS and Linux.
//! - **No Swoole**: Shipped PHP builds exclude Swoole. Custom builds adding
//!   Swoole are unsupported because its request shutdown leaks STDOUT/STDERR
//!   handles and coroutine callbacks are refused.
//! - **Windows differences**: The `build` feature and CLI build/bundle
//!   subcommands (`ripht build`, `builds`, `add`, `remove`, `clean`, `app`,
//!   `spc`) require macOS or Linux. Windows PHP builds omit `readline`,
//!   `pcntl`, and `posix` (and Windows PHP 8.6 omits `zip`; use 8.4 or 8.5 if
//!   you need `zip`). Windows has no `SIGHUP` (use `ServerControl::roll_workers`
//!   or restart) and PHP's OPcache rejects `opcache.preload` on Windows. Each
//!   Windows `ripht.exe` runs the PHP version it was compiled with (`ripht use`
//!   still selects the PHP version Cargo links).
//!
//! # Module map
//!
//! | Module | Feature | Purpose |
//! |---|---|---|
#![cfg_attr(
    feature = "app",
    doc = "| [`app`] | `app` | Discover Composer projects, configure `App`, and run in-process web or console requests. |"
)]
#![cfg_attr(
    not(feature = "app"),
    doc = "| `app` | `app` | Discover Composer projects, configure `App`, and run in-process web or console requests. |"
)]
#![cfg_attr(
    feature = "app",
    doc = "| [`config`] | `app` | Typed `ripht.toml` and `RIPHT_*` settings with per-key origin tracking. |"
)]
#![cfg_attr(
    not(feature = "app"),
    doc = "| `config` | `app` | Typed `ripht.toml` and `RIPHT_*` settings with per-key origin tracking. |"
)]
#![cfg_attr(
    feature = "env",
    doc = "| [`env_vars`] | `env` | Immutable, layered environment variables and `.env` parsing with source provenance. |"
)]
#![cfg_attr(
    not(feature = "env"),
    doc = "| `env_vars` | `env` | Immutable, layered environment variables and `.env` parsing with source provenance. |"
)]
#![cfg_attr(
    feature = "ast",
    doc = "| [`ast`] | `ast` | Parse PHP files and index classes, functions, types, references, and parse errors without linking PHP. |"
)]
#![cfg_attr(
    not(feature = "ast"),
    doc = "| `ast` | `ast` | Parse PHP files and index classes, functions, types, references, and parse errors without linking PHP. |"
)]
#![cfg_attr(
    feature = "run",
    doc = "| [`execution`] | `run` | Request builders, buffered results, headers, PHP error messages, and function-call traces. |"
)]
#![cfg_attr(
    not(feature = "run"),
    doc = "| `execution` | `run` | Request builders, buffered results, headers, PHP error messages, and function-call traces. |"
)]
#![cfg_attr(
    feature = "run",
    doc = "| [`command`] | `run` | Parse and run standard `php` CLI flags (`-r`, `-f`, `-d`, `-l`, `-S`, reflection, `--trace`). |"
)]
#![cfg_attr(
    not(feature = "run"),
    doc = "| `command` | `run` | Parse and run standard `php` CLI flags (`-r`, `-f`, `-d`, `-l`, `-S`, reflection, `--trace`). |"
)]
//! | [`alloc`] | always | Optional `#[global_allocator]` wrapper that tracks live Rust heap bytes and allocations. |
#![cfg_attr(
    feature = "runtime",
    doc = "| [`runtime`] | `runtime` | PHP runtime profile metadata, compiled-in extension records, and license manifests. |"
)]
#![cfg_attr(
    not(feature = "runtime"),
    doc = "| `runtime` | `runtime` | PHP runtime profile metadata, compiled-in extension records, and license manifests. |"
)]
#![cfg_attr(
    feature = "build",
    doc = "| [`build`] | `build` | Apps embedded in the executable, static PHP build recipes, build locks, build store management, and application bundles. |"
)]
#![cfg_attr(
    not(feature = "build"),
    doc = "| `build` | `build` | Apps embedded in the executable, static PHP build recipes, build locks, build store management, and application bundles. |"
)]
#![cfg_attr(
    feature = "serve",
    doc = "| [`host`] | `serve` | Immutable request completions, traces, and worker lifecycle facts from a running HTTP server. |"
)]
#![cfg_attr(
    not(feature = "serve"),
    doc = "| `host` | `serve` | Immutable request completions, traces, and worker lifecycle facts from a running HTTP server. |"
)]
#![cfg_attr(
    feature = "serve",
    doc = "| [`tower`] | `serve` | Mount a PHP worker pool as a Tower service inside your own HTTP server. |"
)]
#![cfg_attr(
    not(feature = "serve"),
    doc = "| `tower` | `serve` | Mount a PHP worker pool as a Tower service inside your own HTTP server. |"
)]
#![cfg_attr(
    feature = "serve",
    doc = "| [`worker`] | `serve` | Linked worker dispatch (`dispatch`, `dispatch_with`) for binaries with an async `main`. |"
)]
#![cfg_attr(
    not(feature = "serve"),
    doc = "| `worker` | `serve` | Linked worker dispatch (`dispatch`, `dispatch_with`) for binaries with an async `main`. |"
)]
#![cfg_attr(
    feature = "extension",
    doc = "| [`extension`] | `extension` | Statically linked Rust extensions with declared capabilities and dependency ordering. |"
)]
#![cfg_attr(
    not(feature = "extension"),
    doc = "| `extension` | `extension` | Statically linked Rust extensions with declared capabilities and dependency ordering. |"
)]
#![cfg_attr(
    feature = "process",
    doc = "| [`process`] | `process` | Process identity, resource sampling, signaling, and kernel-backed process events. |"
)]
#![cfg_attr(
    not(feature = "process"),
    doc = "| `process` | `process` | Process identity, resource sampling, signaling, and kernel-backed process events. |"
)]
#![cfg_attr(
    feature = "terminal",
    doc = "| [`terminal`] | `terminal` | Raw terminal mode with automatic restoration, color detection, and key/mouse input events. |"
)]
#![cfg_attr(
    not(feature = "terminal"),
    doc = "| `terminal` | `terminal` | Raw terminal mode with automatic restoration, color detection, and key/mouse input events. |"
)]
//! | [`advanced`] | always | Lower-level engine, server, watch, native-FFI, and build-contract APIs for custom hosts. |

#[cfg(all(feature = "build", not(any(target_os = "macos", target_os = "linux"))))]
compile_error!("ripht's build feature requires macOS or Linux");

#[cfg(all(
    any(feature = "serve", feature = "runtime-bundle"),
    not(any(target_os = "macos", target_os = "linux", windows))
))]
compile_error!("ripht's serve and runtime-bundle features require macOS, Linux, or Windows");

#[cfg(feature = "app")]
pub use app::App;

#[cfg(feature = "app")]
pub use ripht_app::RiphtConfig;

#[cfg(feature = "ast")]
pub use ripht_php_ast::SourceEngine;

#[cfg(feature = "run")]
pub use ripht_php_sapi::Engine;

#[cfg(feature = "run")]
pub use command::Command;

pub use error::Error;

/// The result of a Ripht facade operation.
pub type Result<T> = core::result::Result<T, Error>;

#[cfg(feature = "env")]
pub use ripht_app::EnvVars;

#[cfg(feature = "app")]
pub mod app;

#[cfg(feature = "app")]
pub mod config {
    //! Typed `ripht.toml` and `RIPHT_*` configuration with per-key origin tracking.
    //!
    //! Use [`RiphtConfig`](crate::RiphtConfig) (or [`App::load_config`](crate::App::load_config))
    //! to read settings and inspect [`ConfigOrigin`] to see whether each key came
    //! from a built-in default, `ripht.toml`, an environment variable, the CLI, or
    //! Rust code.

    pub use ripht_app::{
        ConfigBuilder, ConfigDirectory, ConfigError, ConfigKey, ConfigOrigin, ConfigOverrides,
        ConfigSource, ConfigSourceSite, PhpSelection, SourceLocation, parse_duration,
    };
}

#[cfg(feature = "env")]
pub mod env_vars {
    //! Immutable, layered environment variables with source tracking and `.env` support.
    //!
    //! Build a variable set with [`EnvVars::builder`](crate::EnvVars::builder) and
    //! pass it to PHP via `App::env_vars`. Each variable records which layer set it
    //! and any earlier values it overrode.

    pub use ripht_app::{
        EnvVar, EnvVarInputError, EnvVarIssue, EnvVarIssueKind, EnvVarIssueSeverity, EnvVarKey,
        EnvVarSource, EnvVarValue, EnvVarsBuildError, VarError,
    };
}

#[cfg(feature = "ast")]
pub mod ast {
    //! Typed PHP source records, declarations, references, and project indexes.
    //!
    //! Parse single files or strings with [`SourceEngine`](crate::SourceEngine), or
    //! index an entire Composer project with `App::index`. This module uses the
    //! Mago parser and does not require a PHP build.

    pub use ripht_php_ast::{
        CodeNodeRecord, DeclarationKind, DeclarationQuery, DeclarationQueryPayload,
        DeclarationRecord, DiagnosticLocation, DiagnosticLocationError, DiagnosticProvenance,
        DiagnosticRecord, DiagnosticRecordError, DiagnosticRecordField, DiagnosticSeverity,
        DiagnosticSource, DiagnosticSpan, InvalidRootReason, NodeQuery, NodeQueryPayload,
        ParseErrorRecord, ParsePayload, ProjectIndexPayload, ReferenceQuery, ReferenceQueryPayload,
        ReferenceRecord, SignatureParameterRecord, SourceError, SourceFactQuery,
        SourceFactQueryPayload, SourceFactRecord, SourceFileIdentityRecord, SourceFileRecord,
        SourceInputError, SourceMetadata, SpanRecord, TokenQuery, TokenQueryPayload, TokenRecord,
        TypeQuery, TypeQueryPayload, TypeQueryWarningRecord, TypeRecord,
    };

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub use ripht_php_ast::ProjectIndex;
}

#[cfg(feature = "run")]
pub mod execution {
    //! Request builders, buffered results, PHP error messages, and call traces.
    //!
    //! For high-level Composer project requests, start with `App::get`,
    //! `App::post`, or `App::command`. Use this module directly when building a
    //! [`WebRequest`] or [`CliRequest`] for a standalone PHP script, inspecting
    //! [`ExecutionResult`] headers and errors, or configuring [`TracePatterns`].

    pub use ripht_php_sapi::{
        AbortReason, CliCommand, CliLineAction, CliRequest, CliRequestError, ExecutionContext,
        ExecutionError, ExecutionMessage, ExecutionReport, ExecutionResult, FunctionTrace,
        FunctionTypes, InvalidMethod, Method, PHP_VERSION, ResponseHeader, SyslogLevel,
        TraceContext, TraceError, TraceNode, TracePatterns, TypeSet, ValueKind, WebRequest,
        WebRequestError, from_http_parts, from_http_request,
    };
}

pub mod alloc;

#[cfg(feature = "run")]
pub mod command;

mod error;

#[cfg(any(
    feature = "build",
    all(
        feature = "app",
        feature = "run",
        feature = "runtime-bundle",
        any(target_os = "linux", target_os = "macos")
    )
))]
mod embedded;

#[cfg(all(feature = "app", feature = "native-functions"))]
mod php_class;
#[cfg(all(feature = "app", feature = "native-functions"))]
mod php_function;

#[cfg(all(feature = "app", feature = "native-functions"))]
pub use php_class::PhpClass;
#[cfg(all(feature = "app", feature = "native-functions"))]
pub use php_function::{PhpFunction, PhpFunctionError, PhpNamespace};

#[cfg(feature = "native-functions")]
pub use ripht_php_sapi::native::{PhpException, PhpValue};

#[cfg(feature = "transform")]
mod transform;

#[cfg(feature = "transform")]
pub use transform::{Edit, Rejection, SourceFile, Transform, TransformError};

#[cfg(feature = "serve")]
mod serve;

#[cfg(any(feature = "serve", feature = "native-functions"))]
mod process_env;

#[cfg(feature = "serve")]
pub use ripht_host::{
    Acceptor, Connection, HeldStreams, HeldStreamsError, PhpPool, ProcessModel, RollError,
    RollOutcome, RollRequest, StreamError, StreamHub, StreamMessage, TraceSample,
};
#[cfg(feature = "serve")]
pub use serve::{
    AppPool, AppServer, ApplicationWorkerError, ApplicationWorkerErrorKind, ListenAddress,
    RunningServer, ServeError, ServeErrorKind, ServerControl, WorkerSource,
};

#[cfg(feature = "serve")]
pub mod tower {
    //! Mount a PHP worker pool as a Tower service inside your own HTTP server.
    //!
    //! Pair [`PhpService`] with an [`AppPool`](crate::AppPool) (from `App::pool()`)
    //! when you already own an Axum or Hyper server and want to route selected
    //! paths to PHP workers.

    pub use ripht_host::{Connection, PhpService};
}

#[cfg(feature = "serve")]
pub mod worker {
    //! Linked worker dispatch for binaries with an async entrypoint.
    //!
    //! When your program uses `#[tokio::main]` or builds its own Tokio runtime and
    //! serves PHP with linked workers, call [`dispatch_with`] (or [`dispatch`]) in
    //! synchronous `main` **before** starting Tokio. If the current process was
    //! spawned as a PHP worker, dispatch runs the worker loop and returns
    //! `Ok(true)` so `main` can exit immediately.

    pub use crate::serve::{dispatch, dispatch_with};
}

#[cfg(feature = "serve")]
pub use ripht_host::{
    ShutdownOutcome, ShutdownPhase, ShutdownRequest, ShutdownRequestBuilder, ShutdownRequestError,
    TraceSelection,
};

#[cfg(feature = "runtime-bundle")]
pub use ripht_host::{PhpBuild, PhpBuildError, WorkerBuild};

/// Executes one PHP request in-process and returns its buffered response.
///
/// If PHP has not started yet in this process, execution starts the engine
/// automatically. Call [`Engine::configure`] before this function if you need
/// custom startup settings. For streaming output, lifecycle hooks, or custom
/// response sinks, use the methods on [`Engine`] directly.
///
/// # Errors
///
/// - [`Error::ConcurrentEntry`] if another thread is currently inside PHP.
/// - [`Error::Reentrant`] if called recursively from inside a PHP callback or
///   native function on the same thread.
/// - [`Error::Retired`] if an earlier request's startup failed in this process.
/// - [`Error::Initialization`] or [`Error::Execution`] for PHP startup or
///   execution failures.
#[cfg(feature = "run")]
pub fn run(context: execution::ExecutionContext) -> Result<execution::ExecutionResult> {
    Engine::execute(context).map_err(Error::from)
}

#[cfg(feature = "runtime")]
pub mod runtime {
    //! PHP runtime identity, compiled-in extension records, and license manifests.
    //!
    //! Describes what a static PHP build contains — its PHP version, target
    //! triple, SAPI, compiled extensions, artifact digests, and third-party
    //! licenses — without depending on how the build was produced.

    pub use ripht_runtime_manifest::{
        ArtifactReference, ArtifactReferenceError, BuiltExtension, BuiltExtensions,
        ExtensionArtifact, ExtensionInputs, ExtensionNameError, ExtensionOrigin, ExtensionPreset,
        ExtensionResolutionError, ExtensionSource, LicenseBundleError, LicenseManifestCreateError,
        LicenseManifestError, LicenseManifestJsonError, LicenseManifestProfileError,
        PhpExtensionName, PhpExtensionNameError, ProviderPin,
        RUNTIME_LICENSE_MANIFEST_SCHEMA_VERSION, RUNTIME_PROFILE_METADATA_SCHEMA_VERSION,
        ResolvedExtension, ResolvedExtensions, RuntimeArtifactDigests, RuntimeArtifacts,
        RuntimeLicenseEntry, RuntimeLicenseManifest, RuntimeProfileError, RuntimeProfileJsonError,
        RuntimeProfileMetadata, RuntimeProvenance, RuntimeSapi, RuntimeTargetTriple,
        RuntimeTargetTripleError, ThreadModel,
    };
}

/// Static PHP build recipes, build locks, build store management, and application bundles.
///
/// Use this module on macOS and Linux to define reproducible PHP builds
/// (`RuntimeRecipe`, `RuntimeBuildLock`), manage installed PHP builds
/// (`BuildEntry`, `BuildSelector`), or pack and inspect application bundles
/// (`ApplicationBundle`, `ApplicationBundleBuilder`, `ApplicationManifest`).
///
/// Application bundles package a PHP project's file tree and are separate from
/// `ripht::PhpBuild`, which represents a validated PHP runtime build.
#[cfg(feature = "build")]
pub mod build {
    pub use crate::embedded::{EmbedApp, EmbedAppError, embed_app};
    pub use ripht_app::{ConfigError, DiscoveryError};

    #[cfg(unix)]
    pub use ripht_build::{
        BuildTree, PathRefusal, TreeIdentityError, TreeLimit, UnarchivableReason, UnsupportedKind,
    };

    pub use ripht_build::{
        APPLICATION_BUNDLE_SCHEMA, APPLICATION_MANIFEST_MEMBER, ApplicationBundle,
        ApplicationBundleBuilder, ApplicationBundleError, ApplicationBundleId,
        ApplicationBundleIdError, ApplicationBundleLimits, ApplicationManifest, BuildEntry,
        BuildId, BuildIdError, BuildName, BuildNameError, BuildSapi, BuildSelection, BuildSelector,
        BuildSelectorError, BuildState, BuildStoreListing, BuildVerification, CurrentBuild,
        PackageSourcePolicy, PhpConfigurationLayout, RESOLVED_BUILD_LOCK_SCHEMA_VERSION,
        RUNTIME_RECIPE_SCHEMA_VERSION, ResolvedArtifact, ResolvedArtifactKind,
        ResolvedArtifactRepresentation, ReviewedProviderAcquisitionTools, ReviewedProviderCache,
        ReviewedProviderError, ReviewedStaticPhpCliProvider, RuntimeBuildLock,
        RuntimeBuildLockCreateError, RuntimeBuildLockError, RuntimeBuildLockJsonError,
        RuntimeBuildLockProfileError, RuntimeBuildLockRecipeError, RuntimeGcKeepReason,
        RuntimeGcKept, RuntimeGcLeftover, RuntimeGcLeftoverOutcome, RuntimeGcReport, RuntimeRecipe,
        RuntimeRecipeBuilder, RuntimeRecipeError, RuntimeRecipeJsonError, RuntimeSelectDisposition,
        RuntimeSelectOutcome, SourceOverride, StaticPhpCliBootstrapError,
        StaticPhpCliBootstrapExecution, StaticPhpCliBootstrapOutput,
        acquire_reviewed_static_php_cli_provider, reviewed_static_php_cli_provider,
    };
}

#[cfg(feature = "process")]
pub mod process {
    //! Process identity, resource sampling, signaling, and kernel-backed process events.
    //!
    //! Read live process identity and memory samples with [`ProcessIdentity`]
    //! and [`ProcessSampler`], or send signals with [`ProcessSignal`].
    #![cfg_attr(
        any(target_os = "linux", target_os = "macos"),
        doc = "\nOn macOS and Linux, Process Events waits synchronously on child process exits, work notifications, signals, and deadlines from one thread-bound [`ProcessEventWait`], woken across a fork by a shareable [`WakeSender`]. Events arrive as a nonempty [`EventBatch`] of [`ProcessEvent`] values using opaque tokens rather than raw file descriptors or PIDs."
    )]
    #![cfg_attr(
        not(any(target_os = "linux", target_os = "macos")),
        doc = "\nKernel-backed Process Events (`ProcessEventWait`, `WakeSender`, `EventBatch`, `ProcessEvent`) are available on macOS and Linux."
    )]

    pub use ripht_host::process::{
        ObservedSignal, ProcessIdentity, ProcessIdentityError, ProcessSample, ProcessSampler,
        ProcessSignal, ProcessSignalError, ProcessTopology, ProcessTopologyError,
    };

    #[cfg(unix)]
    pub use ripht_host::process::ProcessSignalOutcome;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub use ripht_host::process::events::{
        EventBatch, ProcessEvent, ProcessEventError, ProcessEventOptions, ProcessEventWait,
        WakeReceiver, WakeSender, WakeStatus, WatchToken, WorkToken, wake_channel,
    };
}

/// Terminal facts, raw-mode input, and automatic terminal restoration.
///
/// Inspect attached terminal dimensions and color support with
/// `inspect_terminal`, switch into raw mode with a `RawMode` guard that
/// restores the terminal on drop, and read normalized keyboard and mouse
/// events with `TerminalInput`.
#[cfg(feature = "terminal")]
pub mod terminal {
    pub use ripht_terminal::{
        AttachedTerminalFacts, ColorCapability, EventReceiver, EventSender, ForegroundStatus,
        KeyboardEnhancementFlags, ProcessGroupId, PublishError, ReceiveError, TerminalEvent,
        TerminalFacts, TerminalInputConfig, TerminalInputError, TerminalInputModes,
        TerminalInputState, TerminalKeyCode, TerminalKeyEvent, TerminalKeyEventKind,
        TerminalKeyEventState, TerminalKeyModifiers, TerminalMediaKey, TerminalModifierKey,
        TerminalMouseButton, TerminalMouseEvent, TerminalMouseEventKind, TerminalNamedKey,
        TerminalSize, UnsupportedInputMode, event_feed, measure_color,
    };

    #[cfg(any(unix, windows))]
    pub use ripht_terminal::{RawMode, TerminalControlError, TerminalInput, inspect_terminal};
}

#[cfg(feature = "serve")]
pub mod host {
    //! Immutable request, trace, and worker lifecycle facts observed by a PHP host.
    //!
    //! Subscribe to a running server's [`FactSubscriber`] to receive [`HostFact`]
    //! events as requests finish, traces are sampled, or workers start and exit,
    //! or read a point-in-time [`HostSnapshot`] for health checks and metrics.

    pub use ripht_host::{
        ControlSnapshot, FactReceiveError, FactSubscriber, HostFact, HostSnapshot,
        HostSnapshotChange, HostSnapshotCursor, HostSnapshotState, HostSnapshotUnavailable,
        PhpAbortReason, PhpExecutionMessage, PhpExecutionReport, PhpMessageLevel, PhpShutdownState,
        PhpTrace, PhpTraceNode, RequestCompletion, RequestId, RequestOutcome, RequestRoute,
        RequestTrace, TraceFunctionTypes, TraceTypeSet, TraceValueKind, WorkerExit, WorkerIdentity,
        WorkerState, WorkerStatus,
    };

    #[cfg(unix)]
    pub use ripht_host::managed_service::{
        ManagedServiceExit, ManagedServiceOutcome, ManagedServiceReadiness, ManagedServiceRefusal,
    };
}

#[cfg(feature = "extension")]
pub mod extension;

/// Lower-level APIs for building custom PHP hosts, streaming sinks, and native bridges.
///
/// Most applications start with top-level types like `App`, `PhpFunction`, and
/// `AppServer`. Reach into this module when you need direct control over
/// `SapiConfig`, custom response sinks, raw native registration, filesystem
/// watchers, worker pools, or static link plans.
pub mod advanced {
    /// Filesystem watching, debounced change batches, and content fingerprints.
    #[cfg(feature = "watch")]
    pub mod watch {
        pub use ripht_host::watch::{
            ContentFingerprint, FilesystemEvent, FilesystemKind, FilesystemWatcher, WatchBatch,
            WatchBatcher, WatchChange, WatchChangeKind, WatchError, WatchMode, relative_watch_path,
        };

        #[cfg(unix)]
        pub use ripht_host::watch::DirectoryIdentity;
    }

    /// Caller-ordered environment-variable resolution, selection, and redaction.
    #[cfg(feature = "env")]
    pub mod env_vars {
        pub use ripht_app::{
            DotenvFile, DuplicateKeyPolicy, EnvVarPattern, EnvVarSelection, EnvVarsBuilder,
            EnvVarsView, Redactor,
        };
    }

    /// Configurable source indexing, structural policy, and compatibility adapters.
    #[cfg(feature = "ast")]
    pub mod ast {
        pub use ripht_php_ast::{
            JsonSourceAdapter, ProjectSourcePolicy, SourceEngineBuilder, SourceFactPolicy,
            SourceRequest, dispatch_query_json, error_json, final_expression_range,
        };

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        pub use ripht_php_ast::{project_php_files, project_watch_directories};
    }

    /// Caller-defined Composer lookup and structural entrypoint discovery.
    #[cfg(feature = "app")]
    pub mod app {
        pub use ripht_app::ApplicationPlan;

        /// Combines a discovered application, environment variables, and runtime identity for an advanced host.
        pub fn plan(
            app: crate::App,
            env_vars: crate::EnvVars,
            runtime: crate::app::RuntimeIdentity,
        ) -> crate::Result<ApplicationPlan> {
            app.into_plan(env_vars, runtime)
        }

        pub use ripht_app::{
            ComposerLocation, ComposerManifestMatch, EntrypointPolicy, discover_entrypoints,
            discover_from, locate_composer_from, parse_composer,
        };
    }

    /// Engine configuration, controls, hooks, and response sinks.
    #[cfg(feature = "run")]
    pub mod execution {
        pub use ripht_php_sapi::{
            AdapterError, BufferedResponseSink, CompileTransform, Compiled, ExecutionControl,
            ExecutionHooks, ExecutionOptions, Executor, IniDirectiveError, MAX_TRACE_NODES,
            MAX_TRACE_PATTERNS, NoOpHooks, OutputAction, PHP_VERSION_ID, PhpSapiAdapter,
            ResponseSink, SapiConfig, SapiError, SinkResult, StreamingCallback,
            StreamingResponseSink, TraceError, TracePatterns, validate_ini_directive,
        };

        #[doc(hidden)]
        pub use ripht_php_sapi::php_path;

        /// Native PHP function registration through the host's SAPI config.
        #[cfg(feature = "native-functions")]
        pub mod native {
            pub use ripht_php_sapi::native::{
                ArgInfo, Call, Class, Function, Handler, NativeError, NativeResult, NativeType,
                OwnedClass, OwnedFunction, PhpKey, PhpResult, ReturnValue, ZendType, ZvalRef,
                builtin_function_names, class_declared, class_name_problem, configure,
                configure_classes, configure_owned, configure_owned_classes, configure_startup,
                invoke, invoke_throwing, zend_string,
            };
        }
    }

    /// Registry handles and helper functions used while registering extensions.
    ///
    /// Includes the per-capability registries (`HostRegistry`, `PhpRegistry`,
    /// `OffloadRegistry` + `OffloadJob`, `DuplexRegistry` + `DuplexSocket`, and
    /// `HostCallRegistry` + `HostCall`), routing types (`MountPrefix`,
    /// `Router`, `routing`, `Bytes`), extraction helpers for custom hosts and
    /// workers (`native_functions`, `owned_native_functions`, `route_mounts`,
    /// `host_calls`, `worker_fingerprint`), and the opt-in built-in extensions
    /// `RuntimeFloorExtension`, `HostControlExtension`, and
    /// `HeldStreamsExtension`.
    #[cfg(feature = "extension")]
    pub mod extension {
        #[cfg(feature = "serve")]
        pub use crate::extension::host::{HostRegistry, route_mounts};

        /// The host call registry handle, the call a handler receives, the
        /// handlers it collects, and the bytes a handler answers with.
        #[cfg(feature = "serve")]
        pub use crate::extension::host_call::{HostCallRegistry, host_calls};
        #[cfg(feature = "serve")]
        pub use axum::body::Bytes;
        #[cfg(feature = "serve")]
        pub use ripht_host::{HostCall, HostCalls};

        pub use crate::extension::fingerprint::worker_fingerprint;

        // Advanced-tier only: the extension's behavior is written against the
        // worker crate's host port, so it stays off the stable `extension` module.
        #[cfg(all(feature = "serve", feature = "native-functions"))]
        pub use crate::extension::host_control::HostControlExtension;

        /// The extension that registers `Ripht\Stream\Native\publish`.
        #[cfg(all(feature = "serve", feature = "native-functions"))]
        pub use crate::extension::held_streams::HeldStreamsExtension;

        /// The duplex endpoint registry handle.
        #[cfg(feature = "native-functions")]
        pub use crate::extension::duplex::DuplexRegistry;

        /// The socket a duplex handler receives, and its std and tokio forms.
        #[cfg(feature = "native-functions")]
        pub use crate::extension::floor::{
            DuplexReadHalf, DuplexSocket, DuplexStdStream, DuplexStream, DuplexWriteHalf,
        };

        /// The offload job registry handle and the job type it registers.
        #[cfg(all(
            feature = "native-functions",
            any(target_os = "linux", target_os = "macos")
        ))]
        pub use crate::extension::offload::{OffloadJob, OffloadRegistry};

        /// The PHP-runtime floor's native functions, the secret its operation
        /// fingerprint is keyed with, the engine process entry that wires the
        /// floor's fork, endpoints, and secret, and its SIGINT/SIGTERM
        /// observation with the `"signals"` endpoint.
        #[cfg(all(
            feature = "native-functions",
            any(target_os = "linux", target_os = "macos")
        ))]
        pub use crate::extension::floor::{
            CapabilityError, CapabilityEvent, CapabilityScope, EngineProcess, EngineProcessError,
            FingerprintSecret, ForkBoot, RuntimeFloorExtension, SecretError, SignalEndpoint,
            SignalShutdown, SignalShutdownWatch, SignalStop, SignalWatch, exit_by_signal,
        };

        #[doc(hidden)]
        #[cfg(all(
            feature = "native-functions",
            any(target_os = "linux", target_os = "macos")
        ))]
        pub use crate::extension::floor::signal_subscriber;

        /// The offload job registry handle and the job type it registers.
        #[cfg(all(feature = "native-functions", windows))]
        pub use crate::extension::offload::{OffloadJob, OffloadRegistry};

        /// The PHP-runtime floor's native functions, the secret its operation
        /// fingerprint is keyed with, and the engine process entry that wires
        /// the floor's fork, offload jobs, and secret.
        #[cfg(all(feature = "native-functions", windows))]
        pub use crate::extension::floor::{
            EngineProcess, EngineProcessError, FingerprintSecret, ForkBoot, RuntimeFloorExtension,
            SecretError, SignalShutdown, SignalStop,
        };

        /// The validated route prefix a mount is served under, its error, and
        /// the prefix-and-router pair the host consumes.
        #[cfg(feature = "serve")]
        pub use ripht_host::{MountPrefix, MountPrefixError, RouteMount};

        /// The router type and route builders extension routes are made with.
        #[cfg(feature = "serve")]
        pub use axum::{Router, routing};

        #[cfg(feature = "native-functions")]
        pub use crate::extension::php::{PhpRegistry, native_functions, owned_native_functions};
    }

    /// Validated runtime bundles and worker-launch values.
    #[cfg(any(feature = "serve", feature = "runtime-bundle"))]
    pub mod runtime {
        pub use ripht_host::{
            RuntimeError, WorkerCommand, WorkerRuntimeIdentity, WorkerRuntimeIdentityError,
        };
    }

    /// Static PHP build and link contracts.
    #[cfg(any(
        feature = "build",
        feature = "build-contract",
        feature = "runtime-bundle"
    ))]
    pub mod build {
        #[cfg(feature = "build")]
        pub use ripht_build::{ApplicationCache, ExtractedApplication, ExtractionDisposition};

        #[cfg(any(feature = "build", feature = "runtime-bundle"))]
        pub use ripht_build::{
            BuildLease, BuildStore, BuildStoreError, RuntimePublicationOutcome,
            RuntimePublicationStoreError,
        };

        #[cfg(feature = "build")]
        pub use ripht_build::{RuntimeGcOptions, RuntimeVerification};

        #[cfg(all(feature = "build", unix))]
        pub use ripht_build::{BuildAssembly, RuntimeAssemblyError, RuntimeBuildError};

        #[cfg(feature = "build")]
        pub use ripht_build::{
            BuildPublicationStore, BuildPublisher, BuildStage, CapturedBuildTool,
            ProviderCommandCancellation, ProviderCommandExecution, ProviderCommandExecutionError,
            ProviderCommandOutcome, ProviderCommandOutput, ProviderCommandPlan,
            ProviderExecutableDisposition, ProviderExecutableError, ProviderExecutablePublication,
            ProviderOutputError, ProviderPlanError, RuntimeActivationMode,
            RuntimePublicationDisposition, RuntimePublicationError, RuntimePublicationInputsError,
            StaticPhpCliBootstrapCancellation, StaticPhpCliBootstrapInputs,
            StaticPhpCliBootstrapTools, StaticPhpCliBuildPlan, StaticPhpCliCommandFailure,
            StaticPhpCliLicenseError, StaticPhpCliOutput, StaticPhpCliOutputReadError,
            StaticPhpCliPlatformCommandFailure, StaticPhpCliPlatformError,
            StaticPhpCliPlatformExecution, StaticPhpCliPlatformInputs, StaticPhpCliPlatformTools,
            StaticPhpCliPrefix, StaticPhpCliPrefixActivation, StaticPhpCliPrefixActivationError,
            StaticPhpCliPrefixBackup, StaticPhpCliPrefixError, StaticPhpCliPrefixIdentity,
            StaticPhpCliProbeExecution, StaticPhpCliProvider, activate_static_php_cli_prefix,
            bootstrap_reviewed_static_php_cli_provider, collect_static_php_cli_platform_inputs,
            ingest_static_php_cli_licenses, materialize_static_php_cli_prefix,
            materialize_static_php_cli_prefix_with_execution, read_static_php_cli_output,
            render_static_php_cli_craft, reuse_reviewed_static_php_cli_provider, source_build_lock,
            static_php_cli_execution_target, validate_runtime_publication_inputs,
        };

        #[cfg(all(feature = "build", target_os = "macos"))]
        pub use ripht_build::resolve_macos_developer_tool;

        #[cfg(any(feature = "build-contract", feature = "runtime-bundle"))]
        pub use ripht_runtime_manifest::{
            GenerateError, LINK_OWNER_ENV, LINK_PLAN, LINK_PLAN_SCHEMA_VERSION,
            LINUX_REQUIRED_LINK_DIRECTIVES, LinkPlanArchive, LinkPlanInput, LinkPlanOutput,
            LinkPlanPlatformInputs, LinkPlanSchema, LinkPlanSourceInputs, LinkPlanTarget,
            MACOS_REQUIRED_LINK_DIRECTIVES, PHP_CONFIG, PHP_MIN_VERSION_ID, PHP_PREFIX_ENV,
            PHP_SECURITY_FLOOR, PHP_VERSION_ENV, PHP_VERSION_ID_CEILING, PHP_VERSION_SELECTORS,
            PhpConfigQueryError, PhpPrefix, PhpRelease, PhpReleaseError, PhpVersionSelectionError,
            PrefixCandidates, PrefixReleaseError, PrefixSelectionError, PrefixValidationError,
            REQUIRED_PHP_HEADERS, StagedLinkPlan, StaticPhpLinkOwner, ValidatedLinkPlan,
            cargo_plan, cargo_plan_from_bytes, check_php_release, check_prefix_release,
            complete_generated_platform_directives, derive_link_plan, docs_rs_enabled,
            fallback_prefixes, generate_link_plan, inspect_link_plan, inspect_link_plan_from_bytes,
            invalid_prefix_message, link_plan_input, link_plan_schema, missing_prefix_message,
            php_include_dir, php_version, prefix_candidates, propagating_directive, query_libs,
            sapi_shim_defines, security_floor, select_php_prefix, selected_prefix_message,
            staged_link_plan, staged_link_plan_entry, validate_runtime_prefix,
        };
    }

    /// Process launch, ownership, output, and wait operations.
    #[cfg(feature = "process")]
    pub mod process {
        #[cfg(unix)]
        pub use ripht_host::process::{
            OwnedProcessRegistry, ProcessLaunch, ProcessLaunchSpec, ProcessOutputActivity,
            ProcessOutputBatch, ProcessOutputLine, ProcessOutputStream, ProcessOutputTerminator,
            ProcessRegistryError, ProcessWait,
        };

        /// Authenticated child failure transport.
        #[cfg(unix)]
        pub mod failure {
            pub use ripht_host::process::failure_conduit::{
                FailureCredentials, FailureDelivery, FailureListener, FailureNotice,
                FailureReceiver, FailureSender,
            };
        }
    }

    /// HTTP hosting, worker-pool, and child-service capabilities.
    #[cfg(feature = "serve")]
    pub mod serve {
        #[cfg(windows)]
        #[doc(hidden)]
        pub use crate::serve::opcache_cache_id;
        pub use crate::serve::{
            ApplicationWorkerInit, ConfiguredServeBuilder, DevelopmentServer,
            DevelopmentWorkerInit, ServeBuilder, is_development_worker, is_worker_process,
            run_application_worker, run_application_worker_with, serve, serve_directory,
        };
        #[doc(hidden)]
        pub use crate::serve::{RollSignal, StopSignal, StopSignals};
        #[cfg(feature = "native-functions")]
        pub use crate::serve::{
            run_application_worker_in, run_application_worker_in_with_php_binary,
            run_development_worker_in,
        };
        pub use ripht_host::ListenerSource;
        pub use ripht_host::{
            AdmissionError, CompletionAction, ConnectionMetadata, ControlError, DeadlineError,
            DynamicRequest, ExitAction, FactChannelError, FactPublishOutcome, FactPublisher,
            ForwardedHeader, HOST_FACT_CAPACITY, HiddenFiles, HostControl, HostRouterConfig,
            HostRouterConfigError, HostRuntime, Job, Lease, MAX_FACT_CAPACITY, MountPrefix,
            MountPrefixError, PhaseDeadline, PhpPlan, PhpRequestPayload, PhpResponseEvent,
            PoolBuildError, PoolConfig, PoolConfigBuilder, PoolConfigError, PoolError,
            PrecompressedEncoding, ProxyNetwork, ProxyNetworkError, PublicRoot,
            RequestProjectionError, ResolverBuildError, ResolverConfig, RestartPolicy, RouteMount,
            RouteMountError, RuntimeAdapter, ScriptPath, ServeMode, ServePlan, ServeRequest,
            ServeResolver, ServerBuilder, SharedHostRuntime, StaticFileError, StaticPlan,
            StatusBody, SymlinkPolicy, TimeoutPhase, TrustedProxies, WorkerControlAction,
            WorkerCount, WorkerMemoryPolicy, WorkerMemoryPolicyError, WorkerPool,
            WorkerProtocolError, WorkerRequestControl, fact_channel, host_router, project_request,
            serve_router, static_response,
        };

        /// Generic child-service lifecycle.
        #[cfg(unix)]
        pub mod managed_service {
            pub use ripht_host::managed_service::{
                ManagedService, ManagedServiceCleanup, ManagedServiceCleanupCompletion,
                ManagedServiceCleanupError, ManagedServiceCompletion, ManagedServiceConfig,
                ManagedServiceControlError, ManagedServiceController, ManagedServiceDrain,
                ManagedServiceFailureGuard, ManagedServiceHealth, ManagedServiceLaunchError,
                ManagedServicePhase, ManagedServiceStatus, ManagedServiceStop, ManagedServiceWait,
                ManagedServiceWaitError,
            };
        }

        /// Authenticated managed-service coordination.
        #[cfg(unix)]
        pub mod service_endpoint {
            pub use ripht_host::service_endpoint::{
                Client, ClientError, Credentials, ENDPOINT_ADDRESS_ENV, ENDPOINT_GENERATION_ENV,
                ENDPOINT_TOKEN_ENV, Endpoint, EndpointActivity, EndpointCommandActivity,
                EndpointConfig, EndpointError, EndpointReservation, Health, Observer, Outcome,
                Phase, Readiness, Snapshot,
            };
        }

        /// Bounded waits for child-process output readers.
        #[cfg(unix)]
        pub mod child_output {
            pub use ripht_host::child_output::{
                Cancel, CancelWatch, ThreadWait, Woken, set_nonblocking, wait_for_output,
                wait_for_threads,
            };
        }

        /// Ordinary PHP worker bootstrap.
        pub mod worker {
            pub use ripht_php_worker::{
                DEFAULT_RESPONSE_BUFFER_LIMIT, PhpWorker, ShutdownRelay, WORKER_ENV, WORKER_TOKEN,
                WorkerEngine, WorkerError, WorkerInputError, WorkerResponseError,
                is_worker_process, trace_observer_requested,
            };
        }
    }
}

/// Opt-in internal APIs for native hosts that need direct backend diagnostics.
pub mod internals {
    /// Process-event implementation APIs behind the `private-process-events` feature.
    #[cfg(feature = "private-process-events")]
    pub mod process_events {
        pub use ripht_host::process::capabilities;

        /// Diagnostics for the process-event backend.
        pub mod events {
            pub use ripht_host::process::events::{ProcessEventOperation, TokenKind};
        }
    }
}
