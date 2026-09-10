#![warn(missing_docs)]

//! The public Ripht facade.
//!
//! Applications select the capabilities they need through features and use
//! this crate without depending on Ripht's internal workspace topology.

#[cfg(feature = "run")]
pub use ripht_php_sapi::RiphtSapi as Engine;

#[cfg(feature = "run")]
pub mod execution {
    //! Embedded PHP request execution.

    pub use ripht_php_sapi::{
        AbortReason, AdapterError, BufferedResponseSink, CliRequest, CliRequestError,
        ExecutionContext, ExecutionControl, ExecutionError, ExecutionHooks, ExecutionMessage,
        ExecutionOptions, ExecutionReport, ExecutionResult, Executor, FunctionTrace, InvalidMethod,
        MAX_TRACE_NODES, MAX_TRACE_PATTERNS, Method, NoOpHooks, OutputAction, PhpSapiAdapter,
        ResponseHeader, ResponseSink, SapiConfig, SapiError, SinkResult, StreamingCallback,
        StreamingResponseSink, SyslogLevel, TraceContext, TraceError, TraceNode, TracePatterns,
        WebRequest, WebRequestError, from_http_parts, from_http_request,
    };
}

#[cfg(feature = "runtime")]
pub mod runtime {
    //! Provider-neutral PHP runtime identity and manifest values.

    pub use ripht_runtime_manifest::{
        ArtifactReference, ArtifactReferenceError, CanonicalExtensionNameError, ExtensionInputs,
        ExtensionNameError, ExtensionResolutionError, ExtensionSource,
        RUNTIME_PROFILE_METADATA_SCHEMA_VERSION, ResolvedExtension, ResolvedExtensions,
        RuntimeArtifactDigests, RuntimeArtifacts, RuntimeProfileError, RuntimeProfileJsonError,
        RuntimeProfileMetadata, RuntimeProvenance, RuntimeSapi, RuntimeTarget, ThreadModel,
    };

    #[cfg(feature = "bundle")]
    pub use ripht_host::{
        RuntimeBundle, RuntimeBundleError, RuntimeError, WorkerCommand, WorkerRuntimeIdentity,
        WorkerRuntimeIdentityError,
    };

    #[cfg(feature = "bundle")]
    pub use ripht_runtime_manifest::{
        CONSUMER_LINKS_STATIC_PHP_FEATURE_ENV, GenerateError, LINK_PLAN,
        LINUX_REQUIRED_LINK_DIRECTIVES, LinkPlanArchive, LinkPlanInput, LinkPlanOutput,
        LinkPlanPlatformInputs, LinkPlanSourceInputs, LinkPlanTarget,
        MACOS_REQUIRED_LINK_DIRECTIVES, PHP_PREFIX_ENV, PhpPrefix, PrefixSelectionError,
        PrefixValidationError, REQUIRED_PHP_HEADERS, StagedLinkPlan, StaticPhpLinkOwner,
        ValidatedLinkPlan, cargo_plan, cargo_plan_from_bytes,
        complete_generated_platform_directives, docs_rs_enabled, fallback_prefixes,
        generate_link_plan, inspect_link_plan, inspect_link_plan_from_bytes,
        invalid_prefix_message, link_plan_input, missing_prefix_message, php_include_dir,
        propagating_directive, sapi_shim_defines, select_php_prefix, staged_link_plan,
        staged_link_plan_entry, validate_runtime_prefix, validate_static_runtime_contract,
    };
}

#[cfg(feature = "serve")]
pub mod serve {
    //! HTTP serving, worker-pool, and managed child-service capabilities.

    pub use ripht_host::{
        AdmissionError, CompletionAction, ConnectionMetadata, ControlError, ControlSnapshot,
        DeadlineError, DynamicRequest, ExitAction, ForwardedHeader, HiddenFiles, HostControl,
        HostRouterConfig, HostRouterConfigError, HostRuntime, HostStatus, Job, Lease,
        PhaseDeadline, PhpAbortReason, PhpExecutionMessage, PhpExecutionReport, PhpMessageLevel,
        PhpPlan, PhpRequestPayload, PhpResponseEvent, PhpShutdownState, PhpTrace, PhpTraceNode,
        PoolBuildError, PoolConfig, PoolConfigBuilder, PoolConfigError, PoolError,
        PrecompressedEncoding, ProxyNetwork, ProxyNetworkError, PublicRoot, RequestProjectionError,
        ResolverBuildError, ResolverConfig, RestartPolicy, RuntimeAdapter, RuntimeError, ServeMode,
        ServePlan, ServeRequest, ServeResolver, SharedHostRuntime, ShutdownOutcome, ShutdownPhase,
        ShutdownRequest, ShutdownRequestError, StaticFileError, StaticPlan, StatusBody,
        SymlinkPolicy, TimeoutPhase, TrustedProxies, WorkerCommand, WorkerControlAction,
        WorkerCount, WorkerExit, WorkerIdentityFacts, WorkerMemoryPolicy, WorkerMemoryPolicyError,
        WorkerPool, WorkerProtocolError, WorkerRequestControl, WorkerRuntimeIdentity,
        WorkerRuntimeIdentityError, WorkerState, WorkerStatus, host_router, project_request,
        serve_router, static_response,
    };

    /// Generic child-service lifecycle.
    pub mod managed_service {
        pub use ripht_host::managed_service::{
            ManagedService, ManagedServiceCleanup, ManagedServiceCleanupError,
            ManagedServiceCompletion, ManagedServiceConfig, ManagedServiceControlError,
            ManagedServiceController, ManagedServiceDrain, ManagedServiceExit,
            ManagedServiceFailureGuard, ManagedServiceHealth, ManagedServiceLaunchError,
            ManagedServiceOutcome, ManagedServicePhase, ManagedServiceReadiness,
            ManagedServiceRefusal, ManagedServiceStatus, ManagedServiceStop, ManagedServiceWait,
            ManagedServiceWaitError,
        };
    }

    /// Exact process identity, observation, and lifecycle authority.
    pub mod process {
        pub use ripht_host::process::{
            OwnedProcessRegistry, ProcessIdentity, ProcessIdentityError, ProcessLaunch,
            ProcessLaunchSpec, ProcessOutputActivity, ProcessOutputBatch, ProcessOutputLine,
            ProcessOutputStream, ProcessOutputTerminator, ProcessRegistryError, ProcessSample,
            ProcessSampler, ProcessSignal, ProcessSignalError, ProcessSignalOutcome,
            ProcessTopology, ProcessTopologyError, ProcessWait,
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

    /// Authenticated managed-service coordination.
    #[cfg(unix)]
    pub mod service_endpoint {
        pub use ripht_host::service_endpoint::{
            Client, ClientError, Credentials, ENDPOINT_ADDRESS_ENV, ENDPOINT_GENERATION_ENV,
            ENDPOINT_TOKEN_ENV, Endpoint, EndpointActivity, EndpointCommandActivity,
            EndpointConfig, EndpointError, EndpointReservation, Health, Observer, Outcome, Phase,
            Readiness, Snapshot,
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
}

#[cfg(feature = "serve")]
pub mod worker {
    //! Ordinary PHP worker bootstrap.

    pub use ripht_php_worker::{
        DEFAULT_RESPONSE_BUFFER_LIMIT, PhpWorker, ProtocolError as WorkerProtocolError,
        ShutdownRelay, WORKER_APPLICATION_STDOUT_FD, WORKER_ENV, WORKER_TOKEN, WorkerEngine,
        WorkerError, WorkerInputError, WorkerResponseError, WorkerRuntimeIdentity,
        is_worker_process,
    };
}
