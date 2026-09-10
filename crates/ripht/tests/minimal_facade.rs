#[cfg(feature = "run")]
#[test]
fn engine_and_execution_types_are_available_from_the_facade() {
    fn accepts_engine(_: &ripht::Engine) {}
    fn accepts_result(_: ripht::execution::ExecutionResult) {}
    fn accepts_error(_: ripht::execution::ExecutionError) {}
    fn accepts_invalid_method(_: ripht::execution::InvalidMethod) {}

    let _ = accepts_engine;
    let _ = accepts_result;
    let _ = accepts_error;
    let _ = accepts_invalid_method;
}

#[cfg(feature = "runtime")]
#[test]
fn runtime_types_are_available_from_the_facade() {
    fn accepts_manifest(_: ripht::runtime::RuntimeProfileMetadata) {}
    fn accepts_error(_: ripht::runtime::RuntimeProfileError) {}

    let _ = accepts_manifest;
    let _ = accepts_error;
}

#[cfg(feature = "serve")]
#[test]
fn serving_and_worker_types_are_available_from_the_facade() {
    fn accepts_host(_: ripht::serve::HostStatus) {}
    fn accepts_process(_: ripht::serve::process::ProcessIdentity) {}
    fn accepts_service(_: ripht::serve::managed_service::ManagedServiceStatus) {}
    fn accepts_worker(_: ripht::worker::WorkerEngine) {}
    fn accepts_host_support(
        _: ripht::serve::PoolConfigError,
        _: ripht::serve::ConnectionMetadata,
        _: ripht::serve::WorkerIdentityFacts,
        _: ripht::serve::WorkerControlAction,
        _: ripht::serve::WorkerProtocolError,
    ) {
    }
    fn accepts_host_runtime_support(
        _: ripht::serve::WorkerRuntimeIdentity,
        _: ripht::serve::WorkerRuntimeIdentityError,
        _: ripht::serve::PhpTrace,
        _: ripht::serve::PhpTraceNode,
    ) {
    }
    fn accepts_worker_errors(
        _: ripht::worker::WorkerProtocolError,
        _: ripht::worker::WorkerInputError,
        _: ripht::worker::WorkerResponseError,
    ) {
    }

    let _ = accepts_host;
    let _ = accepts_process;
    let _ = accepts_service;
    let _ = accepts_worker;
    let _ = accepts_host_support;
    let _ = accepts_host_runtime_support;
    let _ = accepts_worker_errors;
}

#[cfg(all(feature = "serve", unix))]
#[test]
fn unix_service_types_are_available_from_the_facade() {
    fn accepts_failure(_: ripht::serve::process::failure::FailureNotice) {}
    fn accepts_endpoint(_: ripht::serve::service_endpoint::Snapshot) {}
    fn accepts_wait(_: ripht::serve::child_output::ThreadWait) {}
    fn accepts_managed_service_support(
        _: ripht::serve::managed_service::ManagedServiceCleanupError,
        _: ripht::serve::managed_service::ManagedServiceCompletion,
        _: ripht::serve::managed_service::ManagedServiceExit,
        _: ripht::serve::managed_service::ManagedServiceHealth,
    ) {
    }
    fn accepts_managed_service_outcomes(
        _: ripht::serve::managed_service::ManagedServiceLaunchError,
        _: ripht::serve::managed_service::ManagedServicePhase,
        _: ripht::serve::managed_service::ManagedServiceRefusal,
        _: ripht::serve::managed_service::ManagedServiceWaitError,
    ) {
    }
    fn accepts_process_launch(_: ripht::serve::process::ProcessLaunch) {}
    fn accepts_endpoint_support(
        _: ripht::serve::service_endpoint::EndpointError,
        _: ripht::serve::service_endpoint::EndpointReservation,
        _: ripht::serve::service_endpoint::Outcome,
    ) {
    }
    fn assert_wait_output<F>()
    where
        F: std::future::Future<
                Output = Result<
                    ripht::serve::managed_service::ManagedServiceCompletion,
                    ripht::serve::managed_service::ManagedServiceWaitError,
                >,
            >,
    {
    }

    let _ = accepts_failure;
    let _ = accepts_endpoint;
    let _ = accepts_wait;
    let _ = accepts_managed_service_support;
    let _ = accepts_managed_service_outcomes;
    let _ = accepts_process_launch;
    let _ = accepts_endpoint_support;
    let _ = assert_wait_output::<ripht::serve::managed_service::ManagedServiceWait>;
}

#[cfg(feature = "bundle")]
#[test]
fn bundle_types_are_available_from_the_runtime_module() {
    fn accepts_bundle(_: ripht::runtime::RuntimeBundle) {}
    fn accepts_link_plan(_: ripht::runtime::LinkPlanOutput) {}
    fn accepts_bundle_support(
        _: ripht::runtime::GenerateError,
        _: ripht::runtime::WorkerCommand,
        _: ripht::runtime::RuntimeError,
        _: ripht::runtime::WorkerRuntimeIdentity,
        _: ripht::runtime::WorkerRuntimeIdentityError,
    ) {
    }

    let _ = accepts_bundle;
    let _ = accepts_link_plan;
    let _ = accepts_bundle_support;
}
