//! External compile-time consumer of the public Ripht facade.

#[cfg(all(doctest, feature = "full"))]
#[doc = include_str!("../../../README.md")]
mod facade_readme {}

#[cfg(all(doctest, feature = "full"))]
#[doc = include_str!("../../../docs/tutorial.md")]
mod docs_tutorial {}

#[cfg(all(doctest, feature = "full"))]
#[doc = include_str!("../../../docs/calling-php.md")]
mod docs_calling_php {}

#[cfg(all(doctest, feature = "full"))]
#[doc = include_str!("../../../docs/rust-functions.md")]
mod docs_rust_functions {}

#[cfg(all(doctest, feature = "full"))]
#[doc = include_str!("../../../docs/serving.md")]
mod docs_serving {}

#[cfg(all(doctest, feature = "full"))]
#[doc = include_str!("../../../docs/migrating-from-nginx-fpm.md")]
mod docs_migrating_from_nginx_fpm {}

#[cfg(all(doctest, feature = "full"))]
#[doc = include_str!("../../../docs/observing.md")]
mod docs_observing {}

#[cfg(all(doctest, feature = "full"))]
#[doc = include_str!("../../../docs/extending.md")]
mod docs_extending {}

#[cfg(all(doctest, feature = "full"))]
#[doc = include_str!("../../../docs/shipping.md")]
mod docs_shipping {}

#[cfg(all(doctest, feature = "full"))]
#[doc = include_str!("../../../docs/php-command.md")]
mod docs_php_command {}

#[cfg(all(doctest, feature = "full"))]
#[doc = include_str!("../../../docs/reading-source.md")]
mod docs_reading_source {}

#[cfg(all(doctest, feature = "full"))]
#[doc = include_str!("../../../docs/configuration.md")]
mod docs_configuration {}

#[cfg(all(doctest, feature = "full"))]
#[doc = include_str!("../../../docs/how-it-works.md")]
mod docs_how_it_works {}

#[cfg(all(doctest, feature = "full"))]
#[doc = include_str!("../../../docs/limits.md")]
mod docs_limits {}

#[cfg(all(doctest, feature = "full"))]
#[doc = include_str!("../../../crates/ripht-app/README.md")]
mod app_readme {}

#[cfg(all(doctest, feature = "full"))]
#[doc = include_str!("../../../crates/ripht-build/README.md")]
mod build_readme {}

#[cfg(all(doctest, feature = "full"))]
#[doc = include_str!("../../../crates/ripht-console/README.md")]
mod console_readme {}

#[cfg(all(doctest, feature = "full"))]
#[doc = include_str!("../../../crates/ripht-php-ast/README.md")]
mod php_ast_readme {}

#[cfg(all(doctest, feature = "full"))]
#[doc = include_str!("../../../crates/ripht-runtime-manifest/README.md")]
mod runtime_manifest_readme {}

#[cfg(all(doctest, feature = "full"))]
#[doc = include_str!("../../../crates/ripht-terminal/README.md")]
mod terminal_readme {}

#[cfg(feature = "app")]
/// Accepts a discovered PHP application without naming its implementation crate.
pub fn accepts_app(_: &ripht::App) {}

#[cfg(feature = "app")]
/// Preserves project-discovery errors through the facade.
pub fn app_error_source(
    error: &ripht::app::DiscoveryError,
) -> Option<&(dyn std::error::Error + 'static)> {
    std::error::Error::source(error)
}

#[cfg(feature = "app")]
/// Accepts lower-level application discovery controls.
pub fn accepts_app_discovery(
    _: ripht::app::ProjectDiscovery,
    _: ripht::advanced::app::EntrypointPolicy,
    _: ripht::advanced::app::ComposerManifestMatch,
) {
}

#[cfg(all(
    feature = "ast",
    any(target_os = "linux", target_os = "macos")
))]
/// Accepts PHP source intelligence without naming Mago or the leaf crate.
pub fn accepts_source_intelligence(
    _: ripht::SourceEngine,
    _: ripht::ast::ProjectIndex,
    _: ripht::ast::TypeQuery,
    _: ripht::ast::SourceError,
) {
}

#[cfg(feature = "ast")]
/// Accepts configurable source policies through the advanced facade.
pub fn accepts_source_policy(
    _: ripht::advanced::ast::SourceEngineBuilder,
    _: ripht::advanced::ast::ProjectSourcePolicy,
    _: ripht::advanced::ast::SourceFactPolicy,
) {
}

#[cfg(feature = "env")]
/// Accepts immutable environment variables without naming the implementation crate.
pub fn accepts_env_vars(
    _: ripht::EnvVars,
    _: ripht::env_vars::EnvVar,
    _: ripht::env_vars::EnvVarIssue,
) {
}

#[cfg(feature = "env")]
/// Accepts caller-owned environment-variable resolution and selection controls.
pub fn accepts_env_var_controls(
    _: ripht::advanced::env_vars::EnvVarsBuilder,
    _: ripht::advanced::env_vars::EnvVarSelection,
    _: ripht::advanced::env_vars::Redactor,
) {
}

#[cfg(feature = "run")]
/// Accepts the public engine without naming its implementation crate.
pub fn accepts_engine(_: &ripht::Engine) {}

#[cfg(feature = "run")]
/// Accepts a buffered result through the execution module.
pub fn accepts_result(_: ripht::execution::ExecutionResult) {}

#[cfg(feature = "run")]
/// Configures the engine through facade-owned paths only.
pub fn configure_engine(
    config: ripht::advanced::execution::SapiConfig,
) -> Result<(), ripht::advanced::execution::SapiError> {
    ripht::Engine::configure(config)
}

#[cfg(feature = "run")]
/// Accepts a validated web method error.
pub fn accepts_invalid_method(_: ripht::execution::InvalidMethod) {}

#[cfg(feature = "run")]
/// Preserves the execution error source chain through the facade.
pub fn execution_error_source(
    error: &ripht::execution::ExecutionError,
) -> Option<&(dyn std::error::Error + 'static)> {
    std::error::Error::source(error)
}

#[cfg(feature = "transform")]
/// Refuses every PHP file through facade-owned paths only.
pub fn refuse_every_file(
    file: &ripht::SourceFile<'_>,
) -> Result<Vec<ripht::Edit>, ripht::Rejection> {
    Err(ripht::Rejection::at(file.line_of(0), "no PHP file is allowed"))
}

#[cfg(feature = "transform")]
/// Adds a transform to an application without naming Mago or the SAPI crate.
pub fn transformed(app: ripht::App, transform: impl ripht::Transform + 'static) -> ripht::App {
    app.transform(transform)
}

#[cfg(feature = "runtime")]
/// Accepts a provider-neutral runtime manifest.
pub fn accepts_runtime(_: ripht::runtime::RuntimeProfileMetadata) {}

#[cfg(feature = "runtime")]
/// Accepts the typed PHP extension records of a runtime profile.
pub fn accepts_extension_records(
    _: ripht::runtime::PhpExtensionName,
    _: ripht::runtime::PhpExtensionNameError,
    _: ripht::runtime::BuiltExtension,
    _: ripht::runtime::BuiltExtensions,
    _: ripht::runtime::ExtensionArtifact,
    _: ripht::runtime::ExtensionOrigin,
    _: ripht::runtime::ExtensionSource,
) {
}

#[cfg(feature = "runtime")]
/// Builds a canonical name and its records through facade-owned paths.
pub fn extension_record(
    name: &str,
) -> Result<ripht::runtime::BuiltExtension, Box<dyn std::error::Error>> {
    Ok(ripht::runtime::BuiltExtension::builtin(
        ripht::runtime::PhpExtensionName::new(name)?,
        [ripht::runtime::ExtensionSource::Dependency],
        None,
    )?)
}

#[cfg(feature = "runtime")]
/// Preserves the runtime error source chain through the facade.
pub fn runtime_error_source(
    error: &ripht::runtime::RuntimeProfileError,
) -> Option<&(dyn std::error::Error + 'static)> {
    std::error::Error::source(error)
}

#[cfg(feature = "build")]
/// Accepts reproducible runtime inputs and resolved provider identity.
pub fn accepts_runtime_build(
    _: ripht::build::RuntimeRecipe,
    _: ripht::build::RuntimeBuildLock,
    _: ripht::build::ResolvedArtifactRepresentation,
    _: ripht::advanced::build::BuildPublicationStore,
    _: ripht::advanced::build::StaticPhpCliProvider,
    _: ripht::advanced::build::StaticPhpCliPlatformInputs,
    _: fn(
        ripht::advanced::build::StaticPhpCliPrefix,
        &std::path::Path,
    ) -> Result<
        ripht::advanced::build::StaticPhpCliPrefixActivation,
        ripht::advanced::build::StaticPhpCliPrefixActivationError,
    >,
) {
    let _: fn(
        &ripht::runtime::RuntimeTargetTriple,
    ) -> Result<
        ripht::build::ReviewedStaticPhpCliProvider,
        ripht::build::ReviewedProviderError,
    > = ripht::build::reviewed_static_php_cli_provider;
    let _ = (
        ripht::build::RUNTIME_RECIPE_SCHEMA_VERSION,
        ripht::build::RESOLVED_BUILD_LOCK_SCHEMA_VERSION,
    );
}

#[cfg(feature = "build")]
/// Accepts the runtime store read values through facade-owned paths.
pub fn accepts_runtime_store_read_values(
    _: ripht::build::CurrentBuild,
    _: ripht::build::BuildEntry,
    _: ripht::build::BuildSelector,
    _: ripht::build::BuildSelectorError,
    _: ripht::build::BuildState,
    _: ripht::build::BuildVerification,
    _: ripht::build::BuildStoreListing,
) {
}

#[cfg(feature = "build")]
/// Accepts the runtime store selection and collection values.
pub fn accepts_runtime_store_write_values(
    _: ripht::build::RuntimeGcKeepReason,
    _: ripht::build::RuntimeGcKept,
    _: ripht::build::RuntimeGcLeftover,
    _: ripht::build::RuntimeGcLeftoverOutcome,
    _: ripht::build::RuntimeGcReport,
    _: ripht::build::RuntimeSelectDisposition,
    _: ripht::build::RuntimeSelectOutcome,
) {
}

#[cfg(feature = "build")]
/// Accepts the runtime store, its lease, options, and error.
pub fn accepts_runtime_store(
    _: ripht::advanced::build::BuildLease,
    _: ripht::advanced::build::RuntimeGcOptions,
    _: ripht::advanced::build::BuildStore<fn(&std::path::Path) -> Result<(), std::io::Error>>,
    _: ripht::advanced::build::BuildStoreError<std::io::Error>,
    _: ripht::advanced::build::RuntimeVerification,
) {
}

#[cfg(feature = "build")]
const _: fn(
    &ripht::build::RuntimeRecipe,
    ripht::runtime::ProviderPin,
    ripht::runtime::BuiltExtensions,
    Vec<ripht::build::ResolvedArtifact>,
) -> Result<ripht::build::RuntimeBuildLock, ripht::build::RuntimeBuildLockCreateError> =
    ripht::build::RuntimeBuildLock::new_with_resolved_extensions;

#[cfg(feature = "build")]
/// Accepts the reviewed provider bootstrap without a direct process dependency.
pub fn accepts_provider_bootstrap(
    _: ripht::advanced::build::StaticPhpCliBootstrapCancellation,
    _: ripht::build::StaticPhpCliBootstrapExecution,
    _: ripht::advanced::build::StaticPhpCliBootstrapInputs,
    _: ripht::advanced::build::StaticPhpCliBootstrapTools,
) {
}

#[cfg(feature = "build")]
/// Accepts application bundle values and the extractor through facade-owned paths.
pub fn accepts_application_bundle(
    _: ripht::build::ApplicationBundle,
    _: ripht::build::ApplicationBundleBuilder,
    _: ripht::build::ApplicationBundleError,
    _: ripht::build::ApplicationBundleId,
    _: ripht::build::ApplicationBundleIdError,
    _: ripht::build::ApplicationBundleLimits,
    _: ripht::build::ApplicationManifest,
    _: ripht::advanced::build::ApplicationCache,
    _: ripht::advanced::build::ExtractedApplication,
    _: ripht::advanced::build::ExtractionDisposition,
) {
    let _ = (
        ripht::build::APPLICATION_BUNDLE_SCHEMA,
        ripht::build::APPLICATION_MANIFEST_MEMBER,
    );
}

#[cfg(all(feature = "build", unix))]
/// Accepts the refusal values an application bundle reports.
pub fn accepts_bundle_refusals(
    _: ripht::build::TreeIdentityError,
    _: ripht::build::PathRefusal,
    _: ripht::build::TreeLimit,
    _: ripht::build::UnarchivableReason,
    _: ripht::build::UnsupportedKind,
) {
}

#[cfg(feature = "build")]
const _: fn(
    &ripht::build::ApplicationBundleBuilder,
    &mut Vec<u8>,
) -> Result<ripht::build::ApplicationBundle, ripht::build::ApplicationBundleError> =
    |builder, out| builder.write_to(out);

#[cfg(feature = "build-contract")]
/// Accepts the dependency-light static PHP build contract.
pub fn accepts_build_contract(
    _: ripht::advanced::build::LinkPlanInput,
    _: ripht::advanced::build::ValidatedLinkPlan,
) {
}

#[cfg(feature = "runtime-bundle")]
/// Accepts a runtime bundle without enabling execution.
pub fn accepts_bundle(_: ripht::PhpBuild) {}

#[cfg(feature = "runtime-bundle")]
/// Loads a bundle and creates its worker command through facade-owned paths.
pub fn bundle_worker_command(
    path: &std::path::Path,
) -> Result<ripht::advanced::runtime::WorkerCommand, ripht::PhpBuildError> {
    ripht::PhpBuild::open(path)?.worker_command(path)
}

#[cfg(feature = "runtime-bundle")]
/// Accepts the complete bundle support type graph.
pub fn accepts_bundle_support(
    _: ripht::advanced::build::GenerateError,
    _: ripht::advanced::runtime::RuntimeError,
    _: ripht::advanced::runtime::WorkerRuntimeIdentity,
    _: ripht::advanced::runtime::WorkerRuntimeIdentityError,
) {
}

#[cfg(feature = "serve")]
/// Accepts a host snapshot through the stable host module.
pub fn accepts_host(
    _: ripht::host::HostSnapshot,
    _: ripht::host::HostSnapshotCursor,
) {
}

#[cfg(feature = "serve")]
/// Accepts the host snapshot query outcomes through the serving module.
pub fn accepts_host_query(
    _: ripht::host::HostSnapshotChange,
    _: ripht::host::HostSnapshotUnavailable,
) {
}

#[cfg(feature = "serve")]
/// Accepts the complete host support type graph.
pub fn accepts_host_support(
    _: ripht::advanced::serve::PoolConfigError,
    _: ripht::advanced::serve::ConnectionMetadata,
    _: ripht::host::WorkerIdentity,
    _: ripht::advanced::serve::WorkerControlAction,
    _: ripht::advanced::serve::WorkerProtocolError,
) {
}

#[cfg(feature = "serve")]
/// Accepts host runtime identity and trace types.
pub fn accepts_host_runtime_support(
    _: ripht::advanced::runtime::WorkerRuntimeIdentity,
    _: ripht::advanced::runtime::WorkerRuntimeIdentityError,
    _: ripht::host::PhpTrace,
    _: ripht::host::PhpTraceNode,
) {
}

#[cfg(feature = "serve")]
/// Extracts a trace event without naming host implementation crates.
pub fn trace_from_event(
    event: ripht::advanced::serve::PhpResponseEvent,
) -> Option<ripht::host::PhpTrace> {
    match event {
        ripht::advanced::serve::PhpResponseEvent::Trace { trace } => Some(trace),
        _ => None,
    }
}

#[cfg(feature = "serve")]
/// Preserves the serving error source chain through the facade.
pub fn serving_error_source(
    error: &ripht::advanced::runtime::RuntimeError,
) -> Option<&(dyn std::error::Error + 'static)> {
    std::error::Error::source(error)
}

#[cfg(feature = "process")]
/// Accepts exact process observation values without exposing Process Events.
pub fn accepts_process(
    _: ripht::process::ProcessIdentity,
    _: ripht::process::ProcessSample,
    _: ripht::process::ProcessSignal,
    _: ripht::process::ProcessTopology,
) {
}

#[cfg(feature = "terminal")]
/// Accepts terminal facts, events, configuration, and feed endpoints through the facade.
pub fn accepts_terminal(
    _: ripht::terminal::TerminalFacts,
    _: ripht::terminal::TerminalEvent,
    _: ripht::terminal::TerminalInputConfig,
    _: ripht::terminal::EventSender,
    _: ripht::terminal::EventReceiver,
) {
}

#[cfg(all(feature = "terminal", any(unix, windows)))]
/// Accepts terminal input control through the facade on supported platforms.
pub fn accepts_terminal_input(_: ripht::terminal::TerminalInput) {}

#[cfg(feature = "terminal")]
/// Accepts terminal input errors through the facade.
pub fn accepts_terminal_input_error(_: ripht::terminal::TerminalInputError) {}

#[cfg(all(feature = "terminal", any(unix, windows)))]
/// Measures one standard stream and consumes the accessors required by terminal clients.
pub fn inspect_standard_output() -> ripht::terminal::TerminalFacts {
    let facts = ripht::terminal::inspect_terminal(std::io::stdout(), None, None, false);
    let _ = facts.is_terminal();

    if let Some(size) = facts.size() {
        let _ = (size.rows(), size.columns());
    }

    facts
}

#[cfg(feature = "watch")]
/// Accepts filesystem observation through the advanced facade.
pub fn accepts_watch(
    _: &ripht::advanced::watch::FilesystemWatcher,
    _: ripht::advanced::watch::WatchBatch,
    _: ripht::advanced::watch::ContentFingerprint,
) {
}

#[cfg(all(feature = "watch", unix))]
/// Accepts exact directory identity where the platform provides it.
pub fn accepts_directory_identity(_: ripht::advanced::watch::DirectoryIdentity) {}

#[cfg(feature = "native-functions")]
/// Accepts the opt-in native PHP implementation API.
pub fn accepts_native_function(
    _: ripht::advanced::execution::native::Function,
    _: ripht::PhpValue,
) {
}

#[cfg(feature = "native-functions")]
/// Converts JSON through the native PHP value adapter.
pub fn native_value(
    value: serde_json::Value,
) -> Result<ripht::PhpValue, ripht::advanced::execution::native::NativeError> {
    ripht::PhpValue::try_from(value)
}

#[cfg(feature = "private-process-events")]
/// Accepts the private Process Events implementation API.
pub fn accepts_private_process_events(
    _: ripht::internals::process_events::capabilities::CapabilityScope,
    _: ripht::internals::process_events::capabilities::DeliveryGuard,
    _: ripht::internals::process_events::capabilities::Event,
    _: ripht::process::ProcessEventOptions,
    _: ripht::process::WakeStatus,
) {
}

#[cfg(feature = "serve")]
/// Accepts an ordinary PHP worker bootstrap value.
pub fn accepts_worker(_: ripht::advanced::serve::worker::WorkerEngine) {}

#[cfg(feature = "serve")]
/// Accepts worker bootstrap errors without naming the worker leaf.
pub fn accepts_worker_errors(
    _: ripht::advanced::serve::worker::WorkerError,
    _: ripht::advanced::serve::worker::WorkerInputError,
    _: ripht::advanced::serve::worker::WorkerResponseError,
) {
}

#[cfg(all(feature = "process", unix))]
/// Accepts an authenticated service failure notice.
pub fn accepts_failure(_: ripht::advanced::process::failure::FailureNotice) {}

#[cfg(all(feature = "serve", unix))]
/// Accepts all supporting managed-service completion values.
pub fn accepts_managed_service_support(
    _: ripht::advanced::serve::managed_service::ManagedServiceCleanupCompletion,
    _: ripht::advanced::serve::managed_service::ManagedServiceCleanupError,
    _: ripht::advanced::serve::managed_service::ManagedServiceCompletion,
    _: ripht::host::ManagedServiceExit,
    _: ripht::advanced::serve::managed_service::ManagedServiceHealth,
) {
}

#[cfg(all(feature = "serve", unix))]
/// Accepts all supporting managed-service outcome values.
pub fn accepts_managed_service_outcomes(
    _: ripht::advanced::serve::managed_service::ManagedServiceLaunchError,
    _: ripht::advanced::serve::managed_service::ManagedServicePhase,
    _: ripht::host::ManagedServiceRefusal,
    _: ripht::advanced::serve::managed_service::ManagedServiceWaitError,
) {
}

#[cfg(all(feature = "process", unix))]
/// Accepts the exact process launch result.
pub fn accepts_process_launch(_: ripht::advanced::process::ProcessLaunch) {}

#[cfg(all(feature = "process", unix))]
/// Launches one exact child through facade-owned paths.
pub fn launch_process(
    registry: &ripht::advanced::process::OwnedProcessRegistry,
    specification: ripht::advanced::process::ProcessLaunchSpec,
) -> Result<ripht::advanced::process::ProcessLaunch, ripht::advanced::process::ProcessRegistryError>
{
    registry.launch(specification)
}

#[cfg(all(feature = "serve", unix))]
/// Accepts all supporting service-endpoint results.
pub fn accepts_endpoint_support(
    _: ripht::advanced::serve::service_endpoint::EndpointError,
    _: ripht::advanced::serve::service_endpoint::EndpointReservation,
    _: ripht::advanced::serve::service_endpoint::Outcome,
) {
}

#[cfg(all(feature = "serve", unix))]
/// Reserves a managed-service endpoint through facade-owned paths.
pub async fn reserve_endpoint(
    generation: std::num::NonZeroU64,
    config: ripht::advanced::serve::service_endpoint::EndpointConfig,
) -> Result<
    ripht::advanced::serve::service_endpoint::EndpointReservation,
    ripht::advanced::serve::service_endpoint::EndpointError,
> {
    ripht::advanced::serve::service_endpoint::Endpoint::reserve(generation, config).await
}

#[cfg(all(feature = "serve", unix))]
/// Launches a managed service through facade-owned paths.
pub async fn launch_managed_service(
    config: ripht::advanced::serve::managed_service::ManagedServiceConfig,
) -> Result<
    ripht::advanced::serve::managed_service::ManagedService,
    ripht::advanced::serve::managed_service::ManagedServiceLaunchError,
> {
    ripht::advanced::serve::managed_service::ManagedService::launch(config).await
}

#[cfg(all(feature = "serve", unix))]
/// Proves the managed-service future output is facade-nameable.
pub fn assert_managed_service_wait_output<F>()
where
    F: std::future::Future<
            Output = Result<
                ripht::advanced::serve::managed_service::ManagedServiceCompletion,
                ripht::advanced::serve::managed_service::ManagedServiceWaitError,
            >,
        >,
{
}

#[cfg(all(feature = "serve", unix))]
const _: fn() = assert_managed_service_wait_output::<
    ripht::advanced::serve::managed_service::ManagedServiceWait,
>;

#[cfg(feature = "extension")]
struct Named(&'static str);

#[cfg(feature = "extension")]
impl ripht::extension::EngineExtension for Named {
    fn descriptor(&self) -> ripht::extension::ExtensionDescriptor {
        ripht::extension::ExtensionDescriptor::new(
            ripht::extension::ExtensionName::new(self.0).expect("the extension name is valid"),
            ripht::extension::ExtensionVersion::new(1, 0, 0),
        )
    }

    fn register(
        &self,
        _: &mut ripht::extension::ExtensionRegistry<'_>,
    ) -> Result<(), ripht::extension::ExtensionError> {
        Ok(())
    }
}

#[cfg(feature = "extension")]
/// Registers two extensions without naming an implementation crate.
pub fn registers_two_extensions()
-> Result<ripht::extension::RegisteredExtensions, ripht::extension::ExtensionError> {
    ripht::extension::ExtensionSet::default()
        .extension(Named("first"))
        .extension(Named("second"))
        .build()
}

#[cfg(feature = "serve")]
/// Builds an extension route from the advanced extension module alone.
pub fn extension_router() -> ripht::advanced::extension::Router {
    ripht::advanced::extension::Router::new().route(
        "/ping",
        ripht::advanced::extension::routing::get(|| async { "pong" }),
    )
}

#[cfg(feature = "serve")]
const _: fn(
    ripht::advanced::extension::MountPrefix,
    ripht::advanced::extension::Router,
) -> ripht::advanced::extension::RouteMount =
    ripht::advanced::extension::RouteMount::new;

#[cfg(feature = "serve")]
/// Mounts one router through the host registry of an extension registry.
pub fn mounts_a_route(
    registry: &mut ripht::extension::ExtensionRegistry<'_>,
    prefix: ripht::advanced::extension::MountPrefix,
) -> Result<(), ripht::extension::ExtensionError> {
    registry
        .host()?
        .mount(prefix, extension_router())
}

#[cfg(feature = "serve")]
/// Accepts the host registry handle without naming an implementation crate.
pub fn accepts_host_registry(_: &ripht::advanced::extension::HostRegistry<'_>) {
}

#[cfg(feature = "serve")]
const _: fn(
    &ripht::extension::RegisteredExtensions,
) -> Vec<ripht::advanced::extension::RouteMount> =
    ripht::advanced::extension::route_mounts;

#[cfg(feature = "serve")]
const _: fn(
    ripht::advanced::serve::ServeBuilder,
    &ripht::extension::RegisteredExtensions,
) -> ripht::advanced::serve::ServeBuilder = ripht::advanced::serve::ServeBuilder::extensions;

#[cfg(feature = "serve")]
const _: fn(
    &ripht::extension::RegisteredExtensions,
) -> Result<(), ripht::ApplicationWorkerError> =
    ripht::advanced::serve::run_application_worker_with;

#[cfg(feature = "extension")]
const _: fn(&ripht::extension::RegisteredExtensions) -> String =
    ripht::advanced::extension::worker_fingerprint;

#[cfg(any(feature = "serve", feature = "runtime-bundle"))]
/// Reads the fingerprints of an extension mismatch without naming a leaf crate.
pub fn extension_mismatch(
    error: &ripht::advanced::runtime::RuntimeError,
) -> Option<(&str, &str)> {
    match error {
        ripht::advanced::runtime::RuntimeError::ExtensionMismatch { expected, actual } => {
            Some((expected, actual))
        }
        _ => None,
    }
}

#[cfg(all(
    feature = "extension",
    any(feature = "serve", feature = "runtime-bundle")
))]
/// Requires a worker to link exactly the native extensions of a registration.
pub fn expects_extensions(
    command: ripht::advanced::runtime::WorkerCommand,
    registered: &ripht::extension::RegisteredExtensions,
) -> ripht::advanced::runtime::WorkerCommand {
    command.extension_fingerprint(ripht::advanced::extension::worker_fingerprint(
        registered,
    ))
}

#[cfg(any(feature = "serve", feature = "runtime-bundle"))]
const _: fn(&ripht::advanced::runtime::WorkerCommand) -> &str =
    ripht::advanced::runtime::WorkerCommand::expected_extension_fingerprint;

#[cfg(feature = "serve")]
type WorkerBootstrap = fn(
    (),
) -> Result<
    ripht::advanced::serve::worker::WorkerEngine,
    ripht::advanced::serve::worker::WorkerError,
>;

#[cfg(feature = "serve")]
/// Announces the native extensions of a registration from a custom worker.
pub fn announces_extensions(
    worker: ripht::advanced::serve::worker::PhpWorker<(), WorkerBootstrap>,
    registered: &ripht::extension::RegisteredExtensions,
) -> ripht::advanced::serve::worker::PhpWorker<(), WorkerBootstrap> {
    worker.extension_fingerprint(ripht::advanced::extension::worker_fingerprint(
        registered,
    ))
}

#[cfg(all(feature = "serve", feature = "native-functions"))]
/// Adds the opt-in host control extension through the advanced extension module.
///
/// This pins the type only. Running a set that holds it links the PHP engine,
/// which the extension-only test build of this crate does not.
pub fn host_control_set() -> ripht::extension::ExtensionSet {
    ripht::extension::ExtensionSet::default()
        .extension(ripht::advanced::extension::HostControlExtension)
}

#[cfg(feature = "native-functions")]
/// Registers native functions through the PHP registry of an extension registry.
pub fn registers_natives(
    registry: &mut ripht::extension::ExtensionRegistry<'_>,
    functions: &'static [ripht::advanced::execution::native::Function],
) -> Result<(), ripht::extension::ExtensionError> {
    registry
        .php()?
        .functions(functions)
}

#[cfg(feature = "native-functions")]
/// Accepts the PHP registry handle without naming an implementation crate.
pub fn accepts_php_registry(_: &ripht::advanced::extension::PhpRegistry<'_>) {}

#[cfg(feature = "native-functions")]
const _: fn(
    &ripht::extension::RegisteredExtensions,
) -> &'static [ripht::advanced::execution::native::Function] =
    ripht::advanced::extension::native_functions;

#[cfg(feature = "consumer-contract")]
const _: fn(ripht_console::session::SessionSocket) = ripht_console::session::console_session;

#[cfg(feature = "consumer-contract")]
/// Accepts the public process, floor, duplex, allocator, and console types a downstream consumer relies on.
pub fn accepts_consumer_contract(
    _: ripht::advanced::extension::EngineProcess,
    _: ripht::advanced::extension::EngineProcessError,
    _: ripht::advanced::extension::FingerprintSecret,
    _: ripht::advanced::extension::ForkBoot,
    _: ripht::advanced::extension::RuntimeFloorExtension,
    _: ripht::advanced::extension::SignalShutdown,
    _: ripht::advanced::extension::SignalStop,
    _: ripht::advanced::extension::DuplexSocket,
    _: ripht::alloc::CountingAllocator<std::alloc::System>,
    _: ripht_console::element::Element,
    _: ripht_console::session::Config,
    _: ripht_console::theme::Brand,
) {
}

#[cfg(all(feature = "consumer-contract", unix))]
/// Accepts Unix signal observation and exit through facade-owned paths.
pub fn accepts_consumer_signal_contract(
    _: ripht::advanced::extension::CapabilityError,
    _: ripht::advanced::extension::CapabilityScope,
    _: ripht::advanced::extension::SignalEndpoint,
    watch: ripht::advanced::extension::SignalWatch,
) -> Option<ripht::advanced::extension::SignalStop> {
    watch.settle()
}

#[cfg(all(feature = "consumer-contract", unix))]
/// Issues the process-event pair through the exact scope captured by the floor natives.
pub fn opens_consumer_process_event_channel(
    scope: &ripht::advanced::extension::CapabilityScope,
) -> Result<(String, String), ripht::advanced::extension::CapabilityError> {
    scope.create_channel()
}

#[cfg(all(feature = "consumer-contract", unix))]
/// Accepts separate signal drain and cleanup deadlines through facade-owned paths.
pub fn accepts_consumer_signal_shutdown_contract(
    watch: ripht::advanced::extension::SignalShutdownWatch,
) -> Option<ripht::advanced::extension::SignalShutdown> {
    watch.settle()
}

#[cfg(all(feature = "consumer-contract", unix))]
/// Starts separate signal drain and cleanup observation through the facade.
pub fn observes_consumer_signal_shutdown(
    process: &ripht::advanced::extension::EngineProcess,
    drain: std::time::Duration,
    cleanup: std::time::Duration,
) -> Result<ripht::advanced::extension::SignalShutdownWatch, ripht::advanced::extension::EngineProcessError>
{
    process.observe_signals_with_cleanup(drain, cleanup)
}

#[cfg(all(feature = "consumer-contract", unix))]
/// Starts signal shutdown observation with Ripht's default two budgets.
pub fn observes_default_consumer_signal_shutdown(
    process: &ripht::advanced::extension::EngineProcess,
) -> Result<ripht::advanced::extension::SignalShutdownWatch, ripht::advanced::extension::EngineProcessError>
{
    process.observe_signals_for_shutdown()
}

#[cfg(all(test, feature = "extension"))]
mod tests {
    #[test]
    fn two_extensions_register_in_name_order() {
        let names: Vec<String> = super::registers_two_extensions()
            .expect("two extensions register")
            .descriptors()
            .iter()
            .map(|descriptor| descriptor.name().to_string())
            .collect();

        assert_eq!(names, ["first", "second"]);
    }

    #[test]
    fn extensions_that_declare_no_native_functions_have_an_empty_fingerprint() {
        let registered = super::registers_two_extensions().expect("two extensions register");

        assert_eq!(
            ripht::advanced::extension::worker_fingerprint(&registered),
            ""
        );
    }
}
