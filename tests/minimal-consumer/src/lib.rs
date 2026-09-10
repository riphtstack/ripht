#![warn(missing_docs)]

//! External compile-time consumer of the public Ripht facade.

#[cfg(feature = "run")]
/// Accepts the public engine without naming its implementation crate.
pub fn accepts_engine(_: &ripht::Engine) {}

#[cfg(feature = "run")]
/// Accepts a buffered result through the execution module.
pub fn accepts_result(_: ripht::execution::ExecutionResult) {}

#[cfg(feature = "run")]
/// Configures the engine through facade-owned paths only.
pub fn configure_engine(
    config: ripht::execution::SapiConfig,
) -> Result<(), ripht::execution::SapiError> {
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

#[cfg(feature = "runtime")]
/// Accepts a provider-neutral runtime manifest.
pub fn accepts_runtime(_: ripht::runtime::RuntimeProfileMetadata) {}

#[cfg(feature = "runtime")]
/// Preserves the runtime error source chain through the facade.
pub fn runtime_error_source(
    error: &ripht::runtime::RuntimeProfileError,
) -> Option<&(dyn std::error::Error + 'static)> {
    std::error::Error::source(error)
}

#[cfg(feature = "bundle")]
/// Accepts a runtime bundle without enabling execution.
pub fn accepts_bundle(_: ripht::runtime::RuntimeBundle) {}

#[cfg(feature = "bundle")]
/// Loads a bundle and creates its worker command through facade-owned paths.
pub fn bundle_worker_command(
    path: &std::path::Path,
) -> Result<ripht::runtime::WorkerCommand, ripht::runtime::RuntimeBundleError> {
    ripht::runtime::RuntimeBundle::load(path)?.worker_command(path)
}

#[cfg(feature = "bundle")]
/// Accepts the complete bundle support type graph.
pub fn accepts_bundle_support(
    _: ripht::runtime::GenerateError,
    _: ripht::runtime::RuntimeError,
    _: ripht::runtime::WorkerRuntimeIdentity,
    _: ripht::runtime::WorkerRuntimeIdentityError,
) {
}

#[cfg(feature = "serve")]
/// Accepts a host status through the serving module.
pub fn accepts_host(_: ripht::serve::HostStatus) {}

#[cfg(feature = "serve")]
/// Accepts the complete host support type graph.
pub fn accepts_host_support(
    _: ripht::serve::PoolConfigError,
    _: ripht::serve::ConnectionMetadata,
    _: ripht::serve::WorkerIdentityFacts,
    _: ripht::serve::WorkerControlAction,
    _: ripht::serve::WorkerProtocolError,
) {
}

#[cfg(feature = "serve")]
/// Accepts host runtime identity and trace types.
pub fn accepts_host_runtime_support(
    _: ripht::serve::WorkerRuntimeIdentity,
    _: ripht::serve::WorkerRuntimeIdentityError,
    _: ripht::serve::PhpTrace,
    _: ripht::serve::PhpTraceNode,
) {
}

#[cfg(feature = "serve")]
/// Extracts a trace event without naming host implementation crates.
pub fn trace_from_event(event: ripht::serve::PhpResponseEvent) -> Option<ripht::serve::PhpTrace> {
    match event {
        ripht::serve::PhpResponseEvent::Trace { trace } => Some(trace),
        _ => None,
    }
}

#[cfg(feature = "serve")]
/// Preserves the serving error source chain through the facade.
pub fn serving_error_source(
    error: &ripht::serve::RuntimeError,
) -> Option<&(dyn std::error::Error + 'static)> {
    std::error::Error::source(error)
}

#[cfg(feature = "serve")]
/// Accepts exact process identity without exposing Process Events.
pub fn accepts_process(_: ripht::serve::process::ProcessIdentity) {}

#[cfg(feature = "serve")]
/// Accepts an ordinary PHP worker bootstrap value.
pub fn accepts_worker(_: ripht::worker::WorkerEngine) {}

#[cfg(feature = "serve")]
/// Accepts worker bootstrap errors without naming the worker leaf.
pub fn accepts_worker_errors(
    _: ripht::worker::WorkerProtocolError,
    _: ripht::worker::WorkerInputError,
    _: ripht::worker::WorkerResponseError,
) {
}

#[cfg(all(feature = "serve", unix))]
/// Accepts an authenticated service failure notice.
pub fn accepts_failure(_: ripht::serve::process::failure::FailureNotice) {}

#[cfg(all(feature = "serve", unix))]
/// Accepts all supporting managed-service completion values.
pub fn accepts_managed_service_support(
    _: ripht::serve::managed_service::ManagedServiceCleanupError,
    _: ripht::serve::managed_service::ManagedServiceCompletion,
    _: ripht::serve::managed_service::ManagedServiceExit,
    _: ripht::serve::managed_service::ManagedServiceHealth,
) {
}

#[cfg(all(feature = "serve", unix))]
/// Accepts all supporting managed-service outcome values.
pub fn accepts_managed_service_outcomes(
    _: ripht::serve::managed_service::ManagedServiceLaunchError,
    _: ripht::serve::managed_service::ManagedServicePhase,
    _: ripht::serve::managed_service::ManagedServiceRefusal,
    _: ripht::serve::managed_service::ManagedServiceWaitError,
) {
}

#[cfg(all(feature = "serve", unix))]
/// Accepts the exact process launch result.
pub fn accepts_process_launch(_: ripht::serve::process::ProcessLaunch) {}

#[cfg(all(feature = "serve", unix))]
/// Launches one exact child through facade-owned paths.
pub fn launch_process(
    registry: &ripht::serve::process::OwnedProcessRegistry,
    specification: ripht::serve::process::ProcessLaunchSpec,
) -> Result<ripht::serve::process::ProcessLaunch, ripht::serve::process::ProcessRegistryError> {
    registry.launch(specification)
}

#[cfg(all(feature = "serve", unix))]
/// Accepts all supporting service-endpoint results.
pub fn accepts_endpoint_support(
    _: ripht::serve::service_endpoint::EndpointError,
    _: ripht::serve::service_endpoint::EndpointReservation,
    _: ripht::serve::service_endpoint::Outcome,
) {
}

#[cfg(all(feature = "serve", unix))]
/// Reserves a managed-service endpoint through facade-owned paths.
pub async fn reserve_endpoint(
    generation: std::num::NonZeroU64,
    config: ripht::serve::service_endpoint::EndpointConfig,
) -> Result<
    ripht::serve::service_endpoint::EndpointReservation,
    ripht::serve::service_endpoint::EndpointError,
> {
    ripht::serve::service_endpoint::Endpoint::reserve(generation, config).await
}

#[cfg(all(feature = "serve", unix))]
/// Launches a managed service through facade-owned paths.
pub async fn launch_managed_service(
    config: ripht::serve::managed_service::ManagedServiceConfig,
) -> Result<
    ripht::serve::managed_service::ManagedService,
    ripht::serve::managed_service::ManagedServiceLaunchError,
> {
    ripht::serve::managed_service::ManagedService::launch(config).await
}

#[cfg(all(feature = "serve", unix))]
/// Proves the managed-service future output is facade-nameable.
pub fn assert_managed_service_wait_output<F>()
where
    F: std::future::Future<
            Output = Result<
                ripht::serve::managed_service::ManagedServiceCompletion,
                ripht::serve::managed_service::ManagedServiceWaitError,
            >,
        >,
{
}

#[cfg(all(feature = "serve", unix))]
const _: fn() =
    assert_managed_service_wait_output::<ripht::serve::managed_service::ManagedServiceWait>;
