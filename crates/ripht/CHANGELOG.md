# Changelog

## [Unreleased]

### Added

- `AppServer` and `PhpBuildServer` have `connection_idle_timeout`,
  `max_connections`, `request_body_limit`, `request_body_budget`,
  `request_body_timeout`, `response_buffer_limit`, `response_buffer_budget` and
  `trusted_proxies`. `[serve]` and `[serve.trusted_proxies]` in `ripht.toml` set
  the same after `App::load_config`, and a method overrides them.
- `PhpBuildServer::http_settings` applies the limits and trusted proxies of a
  `Config`, and `ripht::config` has `ServeLimits`, `parse_size` and
  `parse_network`.
- `ServeError::get_ref` returns the error a `ServeError` was made from. For one
  of the HTTP server, match `ripht::advanced::serve::HostServeError`.
- `ExtensionError::InvalidRegistration::key`, the refused name, which the text
  shows too.
- `ripht::terminal::{TerminalInputWait, TerminalInputWaker}`.
- `ChildBoot::unlimited` lets a program run any number of PHP children at once.
- `EngineProcess::before_forced_exit` runs a function before a signal ends the
  process (macOS and Linux).
- `DevelopmentServer::child_entry`, `DevelopmentServer::child_autoload` and
  `PhpBuildServer::child_entry` set the method PHP children run, and
  `ripht::advanced::serve::take_worker_child_entry` and
  `take_worker_child_autoload` read it in a worker.
- `PhpClass::new`, `PhpClass::namespace`, `PhpNamespace::name`,
  `ExtensionSet::new` and `ChildBoot::is_valid_entry`.
- `ripht::host::WorkerStopReason`, the reason the server stopped a worker. The
  `worker.exited` and `worker.start_failed` log events have it.
- `WorkerStatus::prespawned_children` and `WorkerState::Retrying`.
- Cargo feature `embed` (`app`, `run`, `dep:ripht-build`) for `EmbeddedApp`
  without `php-build`. `serve` and `full` enable it.
- Re-exported `ripht::advanced::extension::HostCallNameError`,
  `ripht::env_vars::DotenvProblem`, `ripht::build::BuildVerification` and
  `ripht::advanced::serve::ServerListener`.

### Changed

- **Breaking:** `ripht_process_run` answers `child_boot_unavailable` until the
  program sets a method for PHP children with `App::children` or
  `EngineProcess::child_boot`. The refusal has a `message` that says so.
- **Breaking:** One process runs at most 8 PHP children at once unless
  `ChildBoot::max_active` or `ChildBoot::unlimited` says otherwise. Past the
  limit `ripht_process_run` answers `child_capacity`. A child that ended does
  not count, and children still running when their request or script ends are
  ended with it.
- **Breaking:** The `ripht_*` functions, `Ripht\Host\Native\call` and
  `Ripht\Stream\Native\publish` check their arguments as PHP's own functions do
  and throw `TypeError` or `ArgumentCountError`. A name that is not UTF-8 throws
  `ValueError` in the `ripht_*` functions. The refusal reason `internal_error`
  is gone.
- **Breaking:** `PhpRegistry::register_function(name, arg_info, num_args,
  handler)` replaces `PhpRegistry::function` and `function_throwing`. It takes
  no fallback value: an `Err` from the handler is thrown, and a panic becomes
  PHP's `Error`.
- **Breaking:** `DuplexSocket::into_std` returns a `DuplexStdStream` on every
  system. `into()` turns it into a `UnixStream` or, on Windows, a `TcpStream`.
- **Breaking:** The write timeout of `AppServer` and `PhpBuildServer` is 60
  seconds unless set. A connection without an open request closes after 75
  seconds, and up to 1,024 connections, plus one for each held stream allowed,
  are open at once.
- **Breaking:** Every worker that ends is replaced. `RestartPolicy`,
  `PoolConfig::restart`, `RollOutcome::retired` and
  `RollOutcome::stopped_by_policy` are gone, and so are the fields `retired` and
  `stopped_by_policy` of the `server.workers_rolled` log event.
- **Breaking:** `HostFact::WorkerExited::exit` ->
  `reason: Option<WorkerStopReason>`.
- **Breaking:** `Command::parse_with_trace` -> `Command::parse_ripht_run`, which
  also reads `--child-entry`.
- **Breaking:** `ForwardedHeader`, `ProxyNetwork`, `ProxyNetworkError` and
  `TrustedProxies` moved from `ripht::advanced::serve` to `ripht`.
- **Breaking:** The text of an error holds its cause, and `source()` returns
  only a cause the text leaves out. A program that prints the whole chain prints
  each cause once.
- **Breaking:** `EmbedError::Io::source` -> `error`;
  `EmbeddedAppError::Damaged::source` -> `reason`; `EmbedError::Exclude::reason`
  is a `String`.
- **Breaking:** `CommandAction`, `PreparedCommand`, `ReflectionTarget`,
  `CommandStartup` and `IniSelection` are `#[non_exhaustive]`.
- **Breaking:** Host calls need the Cargo feature `native` as well as `serve`.
  Without it, an extension that declares them fails with
  `ExtensionError::CapabilityNotCompiled`.
- **Breaking:** `DevelopmentServer::start` refuses an extension with routes or
  host calls, which the development server does not run.
- On macOS and Linux, closing the terminal of a server that `AppServer::run`
  started stops it as Ctrl-C does. Under `nohup` or a service manager it keeps
  running, and `SIGHUP` always reloads it.
- A write timeout of zero is `ServeErrorKind::Pool` instead of `Host`.
- `ServeErrorKind::RuntimeIdentityMismatch` says "does not match the PHP
  build's" and names both values.
- A PHP child starts in the application's root, or in the directory a command
  was started from. It passes its limit and the files it unpacked on to children
  of its own.
- A child that a served request started leaves `SIGINT` and `SIGTERM` to the
  server. `ripht_process_kill` ends it.
- A prespawned child that fails to start is tried again after 100 ms, doubling
  up to 10 seconds, and the worker writes each reason once.
- `ripht_fd_poll` and `ripht_reactor_wait` end when `max_execution_time` or the
  request timeout is over, so PHP reports its own error or the client gets a
  `504`. `ripht_process_run` waits for a child no longer than `timeout_ms`,
  those two limits or 5 seconds.
- A roll, `SIGHUP` and `reload_on_change` start missing workers and serve the
  release that a link in the application's path names at that moment.
- **Breaking:** Ripht facade, extension, child-boot, server, command, and
  PHP-surface renames:
  - Cargo feature `native-functions` -> `native`.
  - `EmbedApp` -> `AppEmbedder`; `EmbedAppError` -> `EmbedError`;
    `AppRequestError` -> `RequestError`.
  - `PhpFunctionError` -> `PhpNativeError`, with the variants `{Name ->
    InvalidFunction, Namespace -> InvalidNamespace, Parameter ->
    InvalidParameter, Arity -> ParameterCountMismatch, Duplicate ->
    DuplicateFunction, Class -> InvalidClass, Method -> InvalidMethod}`.
  - `EngineExtension` -> `Extension`; `ExtensionSet::extension` -> `add`;
    `ExtensionRegistry::declared` -> `capabilities`;
    `HostCallRegistry::handler`, `DuplexRegistry::endpoint`, and
    `OffloadRegistry::job` -> `register`; `PhpRegistry::functions` ->
    `register_functions`; `SignalEndpoint` -> `SignalEndpointExtension`;
    `"held-streams"` -> `"ripht-held-streams"`.
  - `Error::code()` and `ExtensionError::code()` have underscores instead of
    dots, such as `app.invalid_plan` -> `app_invalid_plan` and `serve.failed` ->
    `serve_failed`.
  - `ForkBoot` -> `ChildBoot`; `ForkBoot::autoload(path)` and `ForkBoot::entry`
    -> `ChildBoot::new(autoload, entry)`, without the `\Ripht\Runtime\ForkChild`
    default; `EngineProcess::fork_boot` -> `child_boot`;
    `EngineProcessError::{AutoloadPath -> InvalidChildBoot, ForkBootAlreadySet
    -> ChildBootAlreadySet, ForkIniBound -> ChildIniTooLarge,
    ForkCompileTransforms -> ChildCompileTransforms}`.
  - Child environment variables and refusal codes: `RIPHT_FORK_CHILD_HANDLE` ->
    `RIPHT_CHILD_HANDLE`, `RIPHT_FORK_CHILD` -> `RIPHT_CHILD_PROCESS`,
    `RIPHT_FORK_CHILD_FD` -> `RIPHT_CHILD_FD`, `RIPHT_FORK_EMBEDDED_CACHE` ->
    `RIPHT_CHILD_EMBEDDED_CACHE`, `RIPHT_FORK_OWNER` -> `RIPHT_CHILD_OWNER`,
    `RIPHT_FORK_SPARE` -> `RIPHT_CHILD_SPARE`; `"fork_entry_unwired"` and
    `"fork_boot_unavailable"` -> `"child_boot_unavailable"`,
    `"fork_ini_unavailable"` -> `"child_ini_unavailable"`, `"fork_ini_bound"` ->
    `"child_ini_too_large"`, `"fork_preamble_bound"` ->
    `"child_preamble_too_large"`.
  - `ServerControl` -> `HostControl` (`set_trace_selection` ->
    `set_trace_patterns`); `ServeBuilder` -> `PhpBuildServer` (added `new` and
    `directory`, `router` -> `router_config`, `trace_selection` ->
    `trace_patterns`, `fork_ini_fits` -> `fits_child_ini`);
    `ConfiguredServeBuilder` -> `ConfiguredPhpBuildServer`; `AppServer::router`
    -> `router_transform`; `DevelopmentServer::router` -> `router_script`;
    `ServeErrorKind::RuntimePathNotUtf8` -> `PhpBuildPathNotUtf8`.
  - `CommandAction::Serve::router` -> `router_script`;
    `CommandTraceSelection` -> `CommandTracePatterns`;
    `CommandParseError::NonUnicodeTracePattern` -> `NonUtf8TracePattern`;
    `OptionError::char` -> `column`.
  - Structured server log field `elapsed_ms` -> `duration_ms`.
- **Breaking:** App, AST, console, and terminal renames:
  - `ripht_app::App` and `ProjectDescriptor` merged into `ripht_app::Project`;
    `App::descriptor` -> `project`; `Psr0Root` and `Psr4Root` -> `PsrRoot`;
    `RiphtConfig` -> `Config`; `ConfigOverrides::runtime_store` -> `build_store`
    (removed `entry_script` and `ConfigError::ConflictingScripts`);
    `Config::runtime_store_path` -> `build_store(&self) -> Option<&Path>`;
    `PhpSelection::Builtin { explicit }` -> `ExplicitBuiltin` /
    `FallbackBuiltin`; `ApplicationPlan::{require_console, require_web}` ->
    `{console_entrypoint, web_entrypoint}`; `VarError::NotUnicode` -> `NotUtf8`.
  - `ripht::ast`: `SOURCE_SCHEMA_VERSION` bumped `1` -> `2`
    (`SourceMetadata::generation` -> `revision`, `relative_file` -> `file`);
    `ProjectIndex::{all_declarations -> declarations, declarations ->
    declarations_of_kind, generation -> revision}`;
    `SourceError::GenerationOverflow` -> `RevisionOverflow`;
    `SourceEngine::index_project` -> `project_summary`; closed `VendorScope`
    replaces `include_vendor: bool`; closed enums (`DeclarationKind`,
    `TypeKind`, `CodeNodeKind`, `ReferenceKind`, `SourceFactKind`, `TargetKind`,
    `TypeQueryFilter`, `Visibility`, `WriteVisibility`, `PropertyShape`) replace
    closed string fields.
  - `ripht_console`: `mod facts` -> `mod profile` (`Facts` ->
    `TerminalProfile`, `Viewport::from_facts` -> `from_profile`);
    `session::{console_session -> serve, session -> serve_with, SessionTerminal
    -> Terminal, SessionWaker -> Waker, SessionSocket -> Socket}`; implemented
    `std::error::Error` for `session::Refusal`; `Element::facts` and
    `Element::listing` methods; `Element::hinting` split into `with_hint` and
    `with_detail`; `Element::input` split into `input` and `password`.
  - `ripht::terminal`: `measure_color` -> `resolve_color`;
    `RawMode::{restore -> suspend, reenter -> resume}`; `DRAIN_BOUND` ->
    `TerminalOutput::DRAIN_TIMEOUT` (Unix); `ReceiveError::Timeout` ->
    `TimedOut`; plain-word `TerminalInputError::InvalidState` Display.
- **Breaking:** Host, control, resolver, service, endpoint, and watch renames:
  - Cargo feature `runtime-bundle` -> `php-build`.
  - `TraceSelection` -> `TracePatterns` (`new()` builder plus `from_lists()`);
    `set_trace_selection` -> `set_trace_patterns`; `trace_selection` ->
    `trace_patterns`.
  - `ControlSnapshot` -> `ShutdownSnapshot` (`generation` -> `revision`);
    `ControlError` -> `ShutdownError`; `ShutdownPhase::Cancelling` ->
    `Canceling` (`"canceling"`); removed `HostSnapshotState` in favor of
    `ShutdownPhase`.
  - `RequestOutcome::Cancelled` -> `Canceled` (`"canceled"`);
    `HostFact::RequestTrace` -> `RequestTraced` (`request_trace` ->
    `request_traced`); `PhpExecutionReport::php_success` -> `succeeded`;
    `PoolConfigError::InvalidIdleTimeout` -> `IdleTimeoutRequired`; log field
    `slot` -> `slot_id`, `selection_generation` -> `trace_revision`.
  - `ResolverConfig::{entry -> front_controller, router -> router_script,
    try_files: Vec<TryFile>}` (exported `TryFile`);
    `ResolverBuildError::{Entry* -> FrontController*, RouterNotAFile ->
    RouterScriptNotAFile, UnsupportedTryFile removed}` and fields `entry` ->
    `front_controller`, `router` -> `router_script`;
    `HostRouterConfig::status_route` -> `with_status_path`; `Connection::tls` ->
    `is_tls`; `HostCalls::handler` -> `register`.
  - `ripht::host::{ManagedServiceExit -> Exit, ManagedServiceOutcome -> Outcome,
    ManagedServiceReadiness -> Readiness, ManagedServiceRefusal -> Refusal}`,
    `ripht::advanced::serve::managed_service::{ManagedService -> Service,
    ManagedServiceController -> Control}`, and the other names of that module
    lose the prefix `ManagedService`; `service_endpoint` v3 renames
    (`ENDPOINT_GENERATION_ENV` -> `ENDPOINT_RUN_ID_ENV`, public `ErrorCode`,
    `Client::request_stop(Stop)`); `child_output::{Cancel -> CancelSignal, Woken
    -> OutputWait}`.
  - `watch` renames: `FilesystemKind` -> `FilesystemEventKind`,
    `FilesystemEvent::rescan` -> `needs_rescan`, `WatchError` -> `Error`,
    `WatchMode` -> `Mode`, `FilesystemWatcher::recommended` -> `native`,
    `WatchChangeKind` -> `ChangeKind`, `WatchChange` -> `Change`, `WatchBatch`
    -> `Batch` (`events` -> `changes`, `rescan` -> `needs_rescan`),
    `WatchBatcher` -> `Batcher`.
  - `PhpBuildError` codes renamed from `runtime_*` to `build_*`:
    `runtime_file_unavailable` -> `build_file_unavailable`,
    `runtime_manifest_invalid` -> `build_manifest_invalid`,
    `runtime_identity_mismatch` -> `build_identity_mismatch`,
    `runtime_licenses_invalid` -> `build_licenses_invalid`,
    `runtime_link_plan_invalid` -> `build_link_plan_invalid`,
    `runtime_built_by_older_ripht` -> `build_from_older_ripht`,
    `runtime_built_by_newer_ripht` -> `build_from_newer_ripht`,
    `runtime_artifact_invalid` -> `build_artifact_invalid`,
    `runtime_lease_failed` -> `build_lease_failed`, `runtime_changed` ->
    `build_changed`, `runtime_target_mismatch` -> `build_target_mismatch`,
    `runtime_host_unsupported` -> `build_host_unsupported`,
    `runtime_php_unsupported` -> `build_php_unsupported`,
    `runtime_worker_failed` -> `build_worker_failed`.
- **Breaking:** Runtime manifest and build store renames:
  - `RIPHT_RUNTIME_STORE` / `[runtime] store` -> `RIPHT_BUILD_STORE` /
    `[build] store`.
  - `RuntimeProfileMetadata` -> `RuntimeProfile`;
    `RUNTIME_PROFILE_METADATA_SCHEMA_VERSION` ->
    `RUNTIME_PROFILE_SCHEMA_VERSION`; `RuntimeProfile::new` takes
    `RuntimeProfileInput`; `RuntimeProfileMetadata::validate` ->
    `ensure_valid`; `RuntimeTargetTriple::triple` -> `as_str` (plus `Display`
    and `AsRef<str>`).
  - `RuntimeLicenseManifest::{validate, validate_runtime_profile,
    validate_bundle}` -> `{ensure_valid, ensure_runtime_profile,
    ensure_notices}`; `LicenseBundleError` -> `LicenseNoticesError`.
  - `check_php_release` -> `ensure_php_release`; `check_prefix_release` ->
    `ensure_prefix_release`; `windows_crt_static_required` ->
    `ensure_windows_crt_static`; `libphp_archives_cli_sapi` ->
    `libphp_contains_cli_sapi`; `docs_rs_enabled` -> `is_docs_rs`;
    `validate_runtime_prefix` -> `ensure_php_prefix`; `GenerateError` ->
    `LinkPlanGenerateError`.
  - `RESOLVED_BUILD_LOCK_SCHEMA_VERSION` -> `RUNTIME_BUILD_LOCK_SCHEMA_VERSION`;
    unified `RuntimeBuildLock::new(recipe, provider, built_extensions,
    artifacts)`; `RuntimeBuildLock::resolved_extensions` -> `built_extensions`;
    `RuntimeBuildLock::{validate, validate_recipe, validate_runtime_profile}` ->
    `{ensure_valid, ensure_recipe, ensure_runtime_profile}`;
    `RuntimeRecipe::validate` -> `ensure_valid`; `ApplicationCache::verify` ->
    `ensure_valid`.
  - `BuildStore::gc` -> `clean(BuildCleanMode::{Apply, DryRun})`;
    `RuntimeGcOptions` -> `BuildCleanMode`; `RuntimeGcReport` ->
    `BuildCleanReport` (`retired` -> `removed`, `dry_run` -> `mode`);
    `RuntimeGcKeepReason` -> `BuildKeepReason`; `RuntimeGcKept` -> `KeptBuild`;
    `RuntimeGcLeftover` -> `CleanLeftover`; `RuntimeGcLeftoverOutcome` ->
    `CleanLeftoverOutcome`.
  - `BuildStore::install(source, Option<mode>)` -> `install(source)` plus
    `#[cfg(unix)] install_and_activate(source, mode)`.
  - `BuildStore::{acquire_lease, acquire_named, acquire_build, acquire_default,
    lease_worker, generation_path}` -> `{lease_current, lease_named,
    lease_build, lease_default, lease_build_worker, build_path}`.
  - `RuntimeActivationMode` -> `BuildActivationMode`;
    `RuntimePublicationOutcome` -> `BuildPublicationOutcome`;
    `RuntimePublicationDisposition` -> `BuildPublicationDisposition`;
    `RuntimePublicationInputsError` -> `BuildPublicationInputsError`;
    `RuntimePublicationStoreError` -> `BuildPublicationStoreError`;
    `RuntimeVerification` -> `BuildVerificationMode`;
    `RuntimeSelectDisposition` -> `BuildSelectDisposition`;
    `RuntimeSelectOutcome` -> `BuildSelectOutcome`; `RuntimeAssemblyError` ->
    `BuildTreeError`; `validate_runtime_publication_inputs` ->
    `ensure_build_publication_inputs`.
  - Error codes: `runtime_not_found` -> `build_not_found`,
    `runtime_identity_mismatch` -> `build_identity_mismatch`, `runtime_invalid`
    -> `build_invalid`, `runtime_not_ready` -> `build_not_ready`,
    `runtime_tree_invalid` -> `build_tree_invalid`, `runtime_build_failed` ->
    `build_failed`.
  - The `static-php-cli` APIs are in `ripht::advanced::build::static_php_cli`,
    without `StaticPhpCli` or `static_php_cli` in their own names:
    `StaticPhpCliLicenseError` -> `LicenseError`, `StaticPhpCliOutput` ->
    `Output`, `StaticPhpCliOutputReadError` -> `OutputReadError`,
    `StaticPhpCliPlatform{CommandFailure, Error, Execution, Inputs, Tools}` ->
    `Platform{CommandFailure, Error, Execution, Inputs, Tools}`,
    `StaticPhpCliPrefix` -> `Prefix`, `StaticPhpCliPrefixError` ->
    `PrefixError`, `StaticPhpCliPrefixIdentity` -> `PrefixIdentity`,
    `collect_static_php_cli_platform_inputs` -> `collect_platform_inputs`,
    `ingest_static_php_cli_licenses` -> `ingest_licenses`,
    `materialize_static_php_cli_prefix` -> `materialize_prefix`,
    `read_static_php_cli_output` -> `read_output`,
    `render_static_php_cli_craft` -> `render_craft`,
    `static_php_cli_execution_target` -> `execution_target`,
    `source_build_lock`, `ProviderPlanError` -> `CraftRenderError`,
    `ProviderExecutableError` -> `HostTargetError`, and `ProviderOutputError` ->
    `OutputError`.
- **Breaking:** Engine and worker renames:
  - `ripht-php-sapi` feature `serde` -> `serde-json`.
  - `ExecutionControl::{is_cancelled, deadline_exceeded}` -> `{is_canceled,
    expire_if_past}`; `ExecutionReport::php_success` -> `succeeded`;
    `ExecutionResult::router_declined` -> `is_router_declined`.
  - `TracePatterns::validate` -> `ensure_valid`; `TypeSet::overflowed` ->
    `is_overflowed`; `Engine::trace_capability` -> `can_trace_functions`;
    `validate_ini_directive` -> `ensure_valid_ini_directive`;
    `Compiled::Reject` -> `Compiled::Rejected`.
  - `native::Handler` -> `Callback`; `Function::required_num_args` ->
    `num_args`; `Call::expect_argc` -> `ensure_arg_count`;
    `class_declared` -> `is_class_declared`;
    `PhpException::{raised, fell_back}` -> `{is_raised, is_fallback}`.
  - `native::{configure, configure_owned, configure_classes,
    configure_owned_classes}` -> `native::Registrations`, which configures the
    engine. `ripht::App` configures it itself, so give `App` its classes as
    `PhpClass`.
  - `native::invoke` takes no fallback value and throws an `Err` from its
    closure; `native::invoke_throwing` -> `native::invoke`.
  - `ConnectionMetadata::tls` -> `is_tls`; `WorkerError::AfterRequest` ->
    `AfterRequestPanic`; `WorkerProtocolError::TraceSelectionGeneration` ->
    `TraceSelectionRevision`; PHP receives shutdown phase `"canceling"`;
    `trace_observer_requested` -> `is_trace_observer_requested`.
- **Breaking:** `AppWebRequest::header` and `AppWebRequest::headers` accept raw
  byte slices (`impl AsRef<[u8]>`).
- **Breaking:** Re-exported `ripht-app`, `ripht-php-ast`, `ripht-php-sapi`,
  `ripht-host`, `ripht-build`, and `ripht-runtime-manifest` signature changes
  (`WorkerProtocolError` and frames of protocol 12, `Config::address() ->
  SocketAddr`, `SourceEngineBuilder::build() -> SourceEngine`,
  `ProjectIndex::query_tokens() -> Result`, `HostCalls::register() -> Result`,
  `PhpKey::Index(i64)`, `ResponseHeader::new` bytes, `ProcessRegistryError`
  fields).
- `App::php_ini` and `[php.ini]` error settings apply to in-process
  `App::get`/`post`/`request` executions, and in-process web requests run in the
  script directory and restore the process working directory afterwards.
- `CommandStartup::sapi_config` sets `implicit_flush = 1` at startup while
  leaving `output_buffering` to `php.ini` / `-d`.
- `App::discover` takes a path of only spaces as a directory with that name. An
  empty path is the current directory.

### Removed

- **Breaking:** Downloading static-php-cli. From `ripht::build`:
  `acquire_reviewed_static_php_cli_provider`,
  `reviewed_static_php_cli_provider`, `ReviewedStaticPhpCliProvider`,
  `ReviewedProviderAcquisitionTools`, `ReviewedProviderCache`,
  `ReviewedProviderError`, `StaticPhpCliBootstrapError`,
  `StaticPhpCliBootstrapExecution` and `StaticPhpCliBootstrapOutput`. From
  `ripht::advanced::build`: `bootstrap_reviewed_static_php_cli_provider`,
  `reuse_reviewed_static_php_cli_provider`, `ProviderExecutableDisposition`,
  `ProviderExecutablePublication`, `StaticPhpCliBootstrapCancellation`,
  `StaticPhpCliBootstrapInputs`, `StaticPhpCliBootstrapTools` and
  `StaticPhpCliCommandFailure`. `ripht build craft.yml --spc <checkout>` builds
  PHP from a static-php-cli checkout.
- **Breaking:** Running a static-php-cli executable, from
  `ripht::advanced::build`: `StaticPhpCliProvider`, `StaticPhpCliBuildPlan`,
  `ProviderCommandPlan`, `ProviderCommandCancellation`,
  `ProviderCommandExecution`, `ProviderCommandExecutionError`,
  `ProviderCommandOutcome`, `ProviderCommandOutput`, `CapturedBuildTool` and
  `resolve_macos_developer_tool`. Use `ripht build`.
- **Breaking:** Assembling a build from static-php-cli's output, from
  `ripht::advanced::build`: `BuildAssembly`, `BuildStore::build` and
  `RuntimeBuildError`. Use `ripht::build::BuildTree::from_prefix_artifact`, then
  `BuildStore::install`.
- **Breaking:** Publishing into a store without `BuildStore`, from
  `ripht::advanced::build`: `BuildPublicationStore`, `BuildPublisher`,
  `BuildStage` and `RuntimePublicationError`. Use `BuildStore::install`.
- **Breaking:** Activating a prefix, from `ripht::advanced::build`:
  `activate_static_php_cli_prefix`, `StaticPhpCliPrefixActivation`,
  `StaticPhpCliPrefixActivationError` and `StaticPhpCliPrefixBackup`.
  `BuildStore::select` sets the default build.
- **Breaking:** Custom limits for running a prefix's PHP, from
  `ripht::advanced::build`: `StaticPhpCliProbeExecution`,
  `StaticPhpCliPrefix::open_with_execution` and
  `materialize_static_php_cli_prefix_with_execution`. Use
  `static_php_cli::Prefix::open` and `static_php_cli::materialize_prefix`.
- **Breaking:** Extension presets, from `ripht::runtime`: `ExtensionPreset` and
  `ExtensionInputs::from_preset`. List the extensions in
  `ExtensionInputs::baseline`.
- **Breaking:** `ripht::build::ResolvedArtifactRepresentation`,
  `ResolvedArtifact::representation`, `ResolvedArtifact::replay_sha256` and
  `ripht::runtime::ProviderPin::execution_target`. A build lock's JSON holds all
  three fields.
- **Breaking:** `ripht::advanced::build::propagating_directive`. Use
  `ripht_runtime_manifest::propagating_directive_for_target`.
- **Breaking:** `BuildStoreError::Selector`, and variants of
  `ProviderExecutableError`, `ProviderOutputError`, `ProviderPlanError`,
  `RuntimeAssemblyError` and `StaticPhpCliPrefixError` that `ripht-build`'s
  changelog lists.
- **Breaking:** Error codes: `provider_output_invalid` from
  `RuntimeAssemblyError`, and `selector_invalid` from `BuildStoreError`.
- **Breaking:** From `ripht::ast`: `DiagnosticRecord` and the eight other
  `Diagnostic` types. From `ripht::advanced::ast`: `dispatch_query_json` and
  `error_json`. Use `JsonSourceAdapter::dispatch`.
- **Breaking:** Methods of `ApplicationPlan`, `ProjectRoot`, `ComposerProject`,
  `DotenvFile` and `EntrypointPolicy` that `ripht-app`'s changelog lists, and
  methods of `ProjectIndex`, `SourceEngine`, `SourceMetadata` and the source
  records that `ripht-php-ast`'s changelog lists.
- **Breaking:** From `ripht::execution`: `TraceContext`. From
  `ripht::advanced::execution`: `AdapterError`, `Executor`, `PhpSapiAdapter`,
  `StreamingCallback`, `native::zend_string` and `native::ZendType`.
  `ripht-php-sapi`'s changelog names what to use instead, and lists the methods
  that are gone.
- **Breaking:** From `ripht::extension`: `Capability::Commands` and
  `Capability::Build`, which every build refused, with
  `ExtensionError::UnsupportedCapability`; and `REGISTRY_API`,
  `ExtensionDescriptor::registry_api`,
  `ExtensionDescriptor::targeting_registry_api` and
  `ExtensionError::IncompatibleRegistryApi`. Error codes:
  `extension.unsupported_capability` and `extension.incompatible_registry_api`.
- **Breaking:** `ripht::host::WorkerExit`. `HostFact::WorkerExited` has a
  `WorkerStopReason`.
- **Breaking:** `ripht::host::PhpShutdownState` and
  `ripht::advanced::serve::worker::ShutdownRelay`, with
  `PhpWorker::shutdown_relay_source` and the `shutdown` fields of
  `PhpResponseEvent`. `HostControl::snapshot` reports a shutdown's phase.
- **Breaking:** From `ripht::advanced::execution`: `TraceError` and
  `TracePatterns`. Use `ripht::execution`.
- **Breaking:** From `ripht::advanced::extension`: `MountPrefix`,
  `MountPrefixError` and `RouteMount`. Use `ripht::advanced::serve`.
- **Breaking:** From `ripht::advanced::extension`: `ForkBoot::autoload_path` and
  `CapabilityEvent`.
- **Breaking:** From `ripht::advanced::serve`: `WorkerPool`, `Job`, `Lease`,
  `CompletionAction`, `ExitAction`, the former `HostControl` (a pool state
  machine), `PhaseDeadline`, `DeadlineError`, `TimeoutPhase::Queue` and
  `TimeoutPhase::Shutdown`. `ripht-host`'s changelog names what to use instead,
  and lists the methods that are gone.
- **Breaking:** `subscribe_facts`, `snapshot_after`, `request_shutdown` and
  `wait_stopped` of `ripht::advanced::serve::HostRuntime`. Call them on
  `HostRuntime::control`.
- **Breaking:** The PHP function `ripht_offload_thread`, which ran a busy loop.
  Register a Rust job and call it with `ripht_offload_call`.
- **Breaking:** `ripht::advanced::extension::signal_subscriber`. The
  `SignalEndpointExtension` extension registers the `"signals"` endpoint.
- **Breaking:** `ripht::advanced::serve::is_worker_process`. Use
  `ripht::advanced::serve::worker::is_worker_process`.
- **Breaking:** `ripht::app::{ProjectDiscovery, ProjectSelection,
  ProjectCandidate}` and `ripht::advanced::app::{discover_from,
  ComposerManifestMatch}`. Use `App::discover`, or
  `ripht::advanced::app::locate_composer_from`, which takes only the directory.
- **Breaking:** `ripht::app::SourceIdentity`, with the `PlanError` variants that
  used it.
- **Breaking:** `EnvVars::history`, `histories`, `issues` and `select`, with
  `ripht::env_vars::{EnvVarIssue, EnvVarIssueKind, EnvVarIssueSeverity}` and
  `ripht::advanced::env_vars::{DuplicateKeyPolicy, EnvVarPattern,
  EnvVarSelection, EnvVarsView}`. `EnvVars::entries` lists every variable with
  its source.
- **Breaking:** `RiphtConfig::to_toml_string` and `ConfigError::NotPortable`.
- **Breaking:** `FilesystemWatcher::watch_verified` and
  `ripht::advanced::watch::{ContentFingerprint, DirectoryIdentity,
  relative_watch_path}`. Use `FilesystemWatcher::watch`.
- **Breaking:** `WebRequestError::InvalidMethod`,
  `RuntimeError::{InvalidRuntimeProfile, MissingChild, NoIdleWorker,
  NoQueuedRequest, StartupCleanup}`, `ExecutionHooks::is_connection_alive` and
  `ResponseSink::is_finished`, which Ripht never returned or called.
- **Breaking:** `TerminalInput::restore`. Use `TerminalInput::suspend`.
- **Breaking:** The `SAPI_INIT_BUF` and `SAPI_BUF_GROWTH` environment variables.
  A buffered response starts at 64 KiB and grows fourfold.
- **Breaking:** From `ripht::app`: `Psr0Root` and `Psr4Root` (use `PsrRoot`).
- **Breaking:** From `ripht::advanced::build`: `LinkPlanArchive`,
  `LinkPlanPlatformInputs`, `LinkPlanTarget`, `PHP_MIN_VERSION_ID`,
  `PHP_VERSION_ID_CEILING`, `cargo_plan`, `invalid_prefix_message`,
  `missing_prefix_message`, `selected_prefix_message`, `staged_link_plan`, and
  the removed `ValidatedLinkPlan` / `LinkPlanSourceInputs` methods.

### Fixed

- **On Windows, stopping a server or replacing a worker could end programs that
  Ripht did not start,** because Windows gives the process ID of a program that
  has ended to a new one. If you run Ripht on Windows, upgrade.
- On Windows, closing the console after Ctrl-C lets the open requests finish.
- On Windows, a PHP child ends when the process that started it ends, even when
  that process is killed. Programs the child started end with the worker of a
  server and keep running under `ripht run`.
- `reload_on_change` stops reloading for a file that PHP writes at each start,
  and logs a warning that names it (`reload.file_ignored`).
- An app can `send()` a request before it serves, and its workers still use the
  serving settings. With `held_streams`, the server refuses to start and names
  `ripht::worker::dispatch_with`, which has to come first.
- The workers of a separate PHP build inherit the server's environment, and
  start without the tracer unless the app configures a trace.
- `serve(plan, build)` follows all of `[serve]` in the plan's `ripht.toml` but
  the address.
- Under `nohup`, workers and the programs PHP starts keep running when the
  terminal closes.
- An engine failure has the same `code()` from a command and from a request, and
  a refused function registration repeats its reason each time.
- The error for a `ChildBoot` path that cannot be made absolute names the path.
- Request bodies up to 128 MiB reach PHP whatever bytes they hold.
- A server whose workers could not start answers again once they can.
- An error for a worker that never got ready names the Ripht version its PHP
  build needs.
- A PHP child that cannot load its autoload file, class or method says which,
  and its entry can have any name PHP allows. An entry that returns nothing ends
  with status 0.
- All output of a PHP child arrives, and programs a child starts do not inherit
  its socket.
- The application's environment cannot set the variables Ripht starts workers
  and children with.
- On Windows, Ctrl-C, Ctrl-Break and a closing console leave the children of a
  request running that the server lets finish.
- The first `ripht_fd_poll` waits as long as it is asked to, and `ripht_fd_read`
  answers at once when asked for 0 bytes.
- `ripht_net_connect` tries every address of a name, and
  `ripht_net_connect_result` names each one and why it failed. Before the
  connection is open it answers `connect_pending`.
- On macOS, a duplex handler and `ripht_fd_read` see every
  `ripht_fd_shutdown_write`, and a signal does not end a waiting
  `ripht_fd_read`.
- PHP's Reflection shows the default values of the `ripht_*` functions'
  parameters.
- Extensions registering an invalid host call name return
  `ExtensionError::InvalidRegistration`.
- Raw header bytes, repeated headers, `PHP_AUTH_*`, and all HTTP, host, process,
  AST, config, build, and terminal fixes from the underlying crates apply
  through `ripht`.

## [0.4.0-beta.13] - 2026-12-28

### Added

- `AppRequestError::UnreadableIniDirective` names a directive whose value PHP
  can't read and where it was set.

### Changed

- An app doesn't start with a value in `[php.ini]` or `App::php_ini` that PHP
  can't read. Previously, PHP dropped every setting after it and started anyway.
- An INI value set through `ConfigBuilder::cli` is read as `php -d` reads it, so
  `/logs/a;b` arrives whole.

### Security

- `App::serve` and the development server run a PHP file whatever the letter case
  of its extension, and treat a symlink as the file it leads to. Previously, on
  macOS, Linux and Windows, they answered `/legacy.PHP` with its source and a
  symlink to `.env` with its content. On macOS and Windows, `/index.PHP` answered
  with source too.

## [0.4.0-beta.12] - 2026-12-27

### Removed

- `CommandAction::prepare` takes no arguments. It ignored the working directory
  it was given: PHP runs in the host process's current directory.

## [0.4.0-beta.11] - 2026-12-27

### Added
- An executable can carry its PHP application, on macOS and Linux.
  `ripht::build::embed_app("hello")` packs a directory from `build.rs`, without
  `vendor/bin` and `.git`, and `App::embedded(ripht::include_app!())` opens it.
  The first start unpacks the files into the user's cache, and later starts reuse
  them. A server sets `EmbeddedApp::cache_dir`, and
  `EmbeddedApp::verify_on_start` checks the files on each start. `App::embedded`
  needs the `serve` feature, or `runtime-bundle` beside the default ones.
- `ripht::build::EmbedApp` leaves paths out of the executable with `exclude`.
  The build stops at `.env`, `.env.*` and Composer's `auth.json` until `exclude`
  or `include` names the file, and at an application with an invalid
  `composer.json` or nothing to run.
- `App::transform` (feature `transform`, part of `full`) runs a Rust
  `Transform` on each PHP file as PHP compiles it, in in-process requests,
  linked workers and their PHP children. It gets the file as a `SourceFile` and
  returns the `Edit`s to make, or a `Rejection` that PHP throws as a
  `CompileError` at the line it names. Every line keeps its number. OPcache
  stores the edited file, apart from those compiled under another
  `Transform::cache_key`. A worker or a PHP child with other transforms than
  its server is refused, and so is a request of an app with other transforms
  than PHP started with. Runtime bundles and application plans refuse an app
  that has any.
- `EngineProcess` refuses `SapiConfig::compile_transform` together with a fork
  boot (`EngineProcessError::ForkCompileTransforms`).

### Fixed
- A `-d` directive in `CommandStartup::directives` keeps a path such as
  `/logs/a~1` whole, as `php -d` does. PHP used to cut it at the `~` and drop
  every directive after it.
- An app without the `native-functions` feature can send a request before it
  serves. Its workers used to stop with "PHP initialization was already
  attempted".
- When a request sent before serving started PHP with other INI entries than
  the server's, the worker reports the first one that differs. It used to serve
  with the request's.
- An app without Rust functions or classes gets PHP's own error on each request
  when PHP was already configured or started. It used to say that the
  application functions could not be registered.
- On Windows, served PHP opens relative paths, and `getcwd()` returns `C:\app`.
  A worker's working directory used to be a `\\?\C:\app` path, and most of
  PHP's file functions refuse those.
- On Windows, an app or a PHP build on a network share works for PHP child
  processes and `extension_dir`: PHP gets `\\server\share`.
- On Windows, `ripht_host_status`, `ripht_host_drain`,
  `ripht_host_recycle_worker`, host calls and publishing to held streams work
  in a request with a `max_execution_time`. They used to answer that no
  execution time was left.

## [0.4.0-beta.10] - 2026-12-26

### Changed
- On Windows, closing the console gives the requests in flight 3 seconds to
  finish before the server stops.

### Fixed
- On Windows, a worker roll starts the new workers on a fresh OPcache. With
  `opcache.validate_timestamps=0` and two or more workers, a rolled server used
  to keep serving the code it had cached.

## [0.4.0-beta.9] - 2026-12-26

### Added
- On Windows, `AppServer::run`, `ServeBuilder` and `DevelopmentServer` serve
  PHP. Under `AppServer::run`, Ctrl-C and Ctrl-Break drain the requests in
  flight, a second one stops the server at once, and closing the console stops
  it before Windows ends the process. A script can't send console events to the server:
  `sapi_windows_generate_ctrl_event` is disabled in every worker. The workers
  of one server share one OPcache, apart from any other server's.
- `AppServer::run` logs a `server.stopping` event (target `ripht::server`)
  when a stop signal arrives, naming the signal and whether the server drains.
- `ripht::advanced::build` exports `BuildLease`, `BuildStore`,
  `BuildStoreError`, `RuntimePublicationOutcome` and
  `RuntimePublicationStoreError` with the `runtime-bundle` feature alone.

### Fixed
- On Windows, an app's entry script reaches PHP without the `\\?\` prefix, so
  `App` requests no longer fail with "Failed opening required".

## [0.4.0-beta.8] - 2026-12-26

### Added
- `App::children` (features `serve` and `native-functions`) configures
  single-use PHP children for linked servers and pools with
  `RuntimeFloorExtension`. `ForkBoot` names the Composer autoloader each child
  requires, plus an optional bootstrap file, the public static method each
  child runs (required, set with `.entry("Class::method")`), how many run at
  once in each worker (default 8), and how many each worker keeps booted ahead
  of time (none by default).
- `ripht_process_run` accepts a `timeout_ms` option. When the deadline kills
  the child, `ripht_process_reap` reports `timed_out: true`.

### Fixed
- On Linux, a `ripht_process_run` child starts with an empty signal mask, as on
  macOS. Before, it inherited the mask of the script's thread, so a script that
  blocked SIGINT and SIGTERM gave its child the same block.
- A descriptor `ripht_fd_arm` arms again keeps reporting readable while unread
  bytes remain, so reading a reply one chunk at a time no longer stalls after the
  first chunk.
- A request for a PHP child that arrives while a prespawned spare is still
  booting waits for that spare (up to 5 s) instead of starting a cold child.

## [0.4.0-beta.6] - 2026-12-21

### Added
- `AppServer::write_timeout` and `ServeBuilder::write_timeout` close a
  connection whose writes stay pending that long with none completing; off
  unless set. Either wins over `[serve] write_timeout` in the configuration
  the app or application plan carries.

### Changed
- `DevelopmentServer` serves with `SymlinkPolicy::Allow`, so a directory linked
  into the document root is served wherever it leads, as `php -S` does.
  `ScriptPath` is re-exported beside `PhpPlan`.
- **Breaking:** `PhpPlan::script_filename`, reached through `ripht::advanced`,
  is a `ScriptPath`; `as_path()` reads it.
- A process that an offload job or a duplex handler starts with
  `std::process::Command` starts with every signal except the synchronous
  faults blocked, so `SIGTERM` and Ctrl-C do not end it and a shell's `wait`
  can hang. Clear the mask with `pre_exec`, as `OffloadJob`'s documentation
  shows.

### Fixed
- A `ripht_process_run` child whose autoload file is missing or unreadable, or
  doesn't provide `Ripht\Runtime\ForkChild`, exits 98 with a message on
  stderr naming the file and the `ripht/ripht-php` package, instead of a
  fatal error.
- The threads the runtime floor starts (the signal watcher, offload jobs and
  duplex handlers) block every signal except the synchronous faults, so PHP
  receives the signals it blocks on its own thread.

## [0.4.0-beta.5] - 2026-12-20

### Added
- A bundled PHP server start logs `worker.commands_checked` (workers,
  `duration_ms`) once it has checked the PHP build for every worker command.

### Changed

- A bundled PHP server checks the PHP build once while preparing its worker
  commands, not once per worker.
- An uncaught fatal error in a web request (`app.get(...).send()` or a
  served request) changes an unsent `200` response to `500` with
  `display_errors` on or off. An explicitly selected non-200 status or
  a status already sent stays in place.

## [0.4.0-beta.4] - 2026-12-18

### Added
- `PhpBuild::open_in_worker` and the `WorkerBuild` it returns: a worker's load
  of the generation its host started it from, without re-reading the
  executables and archives the host hashed.
- `App::serve` accepts an already bound TCP listener. `AppServer::acceptor`
  and `ServeBuilder::acceptor` support caller-provided TLS and ALPN.
- `Capability::HostCall` and `ExtensionRegistry::host_calls`:
  `registry.host_calls()?.handler(name, |call: HostCall| async move { .. })`
  registers an async handler in the host that PHP calls with
  `Ripht\Host\Native\call(string $name, string $payload = '', ?float $timeout = null): string`.
  A failure throws `RuntimeException` whose message starts with the reason and
  whose code is its number. `App::serve`, `App::pool` and
  `ServeBuilder::extensions` run the handlers, and a worker without the
  extension is refused at its handshake. `ripht::advanced::extension` exports
  `HostCallRegistry`, `HostCall`, `HostCalls`, `Bytes` and `host_calls`.
- Held streams: `AppServer::held_streams`, `AppPool::held_streams` and
  `ServeBuilder::held_streams` let PHP hand a server-sent event stream to the
  host with a `Ripht-Stream: <channel>` header, so the worker is free while
  the client stays connected. `RunningServer::streams` and `PhpPool::streams`
  publish from Rust, and linked workers register
  `Ripht\Stream\Native\publish(string $channel, string $data, ?string $event = null, ?string $id = null): int`.
  The crate root exports `HeldStreams`, `HeldStreamsError`, `StreamHub`,
  `StreamMessage` and `StreamError`, and `ripht::advanced::extension` exports
  `HeldStreamsExtension` for processes Ripht doesn't start.
- `App::pool` starts linked PHP workers for a caller-owned Tower server and
  returns a `PhpPool`. `ripht::tower::PhpService::fallback_for` offers PHP
  requests with unmatched routes or methods. `Connection` is available in
  the crate root and `ripht::tower`.
- `AppServer::router` and `ServeBuilder::router_transform` add Rust routes
  and middleware before Ripht binds the listener and starts PHP workers.
- `AppServer::traced_workers(n)` and `AppPool::traced_workers(n)` start only
  `n` workers with the function tracer, and `trace_sample(TraceSample)`
  chooses which requests they record (every request by default, one in `n`,
  or a function of the request). Sampled requests prefer a traced worker and
  the others an untraced one, and neither waits for its kind. Served traces
  carry each call's start offset and the trace's Unix start time, and
  `TracePatterns::capture_types(true)` on `App::trace` adds each function's
  argument and return types: `ripht::execution::{FunctionTypes, TypeSet,
  ValueKind}` in process, and `ripht::host::{TraceFunctionTypes, TraceTypeSet,
  TraceValueKind}` in served traces.
- `ServerControl::roll_workers` replaces every PHP worker without closing
  the listener; `PhpPool::control` rolls a pool behind a caller-owned server
  the same way. `RollRequest`, `RollOutcome` and `RollError` are in the crate
  root. A roll reads PHP's startup files and OPcache afresh; `App::php_ini`,
  `[php.ini]` and the worker executable stay as the server started.
- `AppServer::run` replaces every worker on SIGHUP, one at a time, and logs
  the outcome through `tracing`; a SIGINT or SIGTERM during the roll still
  drains.
- `AppServer::reload_on_change(paths)`, with the `watch` feature, replaces
  every worker after files under `paths` change, keeping one old worker
  serving until a replacement is ready. `ServeErrorKind::Watch` reports a
  path that could not be watched.
- `AppServer::process_model` and `ProcessModel`. Served workers fork from one
  process that started PHP once, by default on macOS and Linux, and share its
  OPcache: a worker that replaces another serves its first request from the
  shared cache. `ProcessModel::Exec`, the default on Windows, starts each
  worker as its own run of the executable. Under `Fork`, output a program
  writes to stdout before dispatching no longer reaches a worker's protocol
  stream.
- `PhpNamespace` builds typed functions under one validated PHP namespace
  (`let php = PhpNamespace::new("Acme\\Text")?; php.function("slugify", ..)`),
  and `App::functions` registers several at once.
- `PhpFunction::name`, `PhpFunction::namespace` and
  `PhpFunction::php_declaration`, which prints the PHP stub declaration
  (`function slugify(string $text): string {}`).
- `PhpFunctionError::ExtensionDuplicate`: `App::serve` refuses an app
  function whose PHP name an extension of the app also registers.
- `PhpClass<T>`: a final PHP class built from closures, whose objects each
  hold one Rust `T` that Rust drops when PHP frees the object
  (`php.class::<Quote>("Quote")?.constructor(..)?.method(..)?.static_method(..)?`).
  `App::class` and `App::classes` register it in-process and in served linked
  workers, and `PhpClass::php_declaration` prints its PHP stub. PHP refuses to
  clone, serialize or extend it. New `PhpFunctionError` variants: `Class`,
  `Method`, `DuplicateMethod`, `MissingConstructor` and `DuplicateClass`.
- A typed function or method can return `&'static str`.
- `App::php_ini(name, value) -> App` and the application's `[php.ini]` table:
  INI entries PHP starts with, in-process and in every served worker, over
  php.ini, `PHPRC` and `PHP_INI_SCAN_DIR`, so `PHP_INI_SYSTEM` directives
  apply. `App::php_ini` wins over `[php.ini]` whichever is set first. A
  directive PHP does not know fails the request or the server's startup with
  `AppRequestError::UnknownIniDirective`, naming it and where it was set.
- `ServeBuilder::php_ini` starts a `serve_directory` server's workers with a
  configuration's INI entries; `serve` takes them from the plan's configuration.
  `ServeBuilder::fork_ini_fits` says whether a worker whose PHP forks can hand
  them to its children.
- `AppRequestError::PhpIniConflict { directive }`: an in-process request of an
  app whose INI entries differ from those PHP in the process was configured
  with.

### Changed
- Plain TCP listeners accept HTTP/2 with prior knowledge as well as HTTP/1.1.
- **Breaking:** `NativeFunction` is `PhpFunction` and `NativeFunctionError` is
  `PhpFunctionError`.
- **Breaking:** `advanced::build` re-exports `LINK_PLAN_SCHEMA_VERSION`,
  `LinkPlanSchema` and `link_plan_schema`, and no longer re-exports
  `validate_static_runtime_contract`.
- A typed function's name may be namespaced (`Acme\Text\slugify`); one leading
  `\` is dropped. Function, extension native and parameter names follow PHP's
  rules for names a script could declare: a keyword short name, a first segment
  `namespace` and the parameter name `$this` are refused, and identifiers may
  use bytes `0x80`-`0xff`.
- **Breaking:** `ApplicationWorkerInit` carries the worker's INI entries, and
  the worker protocol is version 9: a worker built by an earlier Ripht refuses
  this Ripht's init frame. A served app's worker that fails to start sends its
  error to the host, and the startup error names it with
  `ServeErrorKind::WorkerNotReady`, as it does for a bundle's worker that ends
  before its handshake.

### Fixed
- A served worker no longer reads and hashes its own executable, the php
  executable and the static PHP archives at startup; the host checks them
  before it starts the worker. On a slow machine those reads could use up the
  worker startup deadline.

## [0.4.0-beta.3] - 2026-12-13

### Fixed
- A served app's `php.ini` decides `display_errors` and `log_errors`, as under
  PHP-FPM. Without one, both stay on.

### Added
- The README and the guides under `docs/`: calling PHP, Rust functions,
  serving, migrating from nginx and PHP-FPM, observing, extending, shipping,
  Ripht as `php`, reading source, configuration, how it works and limits.
- `App::trace(TracePatterns)` traces the PHP functions it selects in the app's
  requests: `send()` and `output()` results carry the call tree, and a served
  app publishes `HostFact::RequestTrace`. It replaces `[serve.trace]` and
  works beside `App::function`. `ripht::execution` re-exports `TracePatterns`
  and `TraceError`, and `Error::Trace` (code `trace.failed`) reports a refused
  selection or an engine started without the tracer.
- `App::extensions(build)` serves an app with extensions: Rust routes mounted
  beside PHP and, with `native-functions`, offload jobs, duplex endpoints and
  extension native functions in the linked workers. The parent and every worker
  call `build` for their own set, and a worker whose set differs is refused at
  its handshake. `send()` and `output()` on such an app return
  `AppRequestError::ExtensionsNeedServe`; a bundled worker source refuses it
  with `ServeErrorKind::Extensions`.
- `ripht::worker::dispatch_with` is available with `serve`, without
  `native-functions`.
- First release: the public facade for embedded PHP execution and serving.
- `extension_dir` defaults to `lib/php/extensions` under the install root for
  a PHP command on Unix (the directory above the executable's `bin`) and under
  the runtime bundle's root for a serve worker; `php.ini`, and a command's `-c`
  and `-d`, override it. A root whose `lib/php/extensions` path is not UTF-8 refuses to
  start: a PHP command with `CommandConfigError::NonUtf8ExtensionDir`, and a
  serve worker with an `ApplicationWorkerErrorKind::Configure` error whose
  source is that error.
- A runtime bundle that records a PHP release other than the one the binary
  links, compared as the whole `PHP_VERSION` (`8.6.0RC6` is not `8.6.0`), is
  refused by name: serve startup fails with `ServeErrorKind::PhpVersionMismatch`
  before any worker starts, and the standard worker refuses it before announcing
  readiness.
