#![warn(missing_docs)]

//! The public Ripht facade.
//!
//! Applications select the capabilities they need through features and use
//! this crate without depending on Ripht's internal workspace topology.

#[cfg(all(
    any(feature = "build", feature = "serve", feature = "runtime-bundle"),
    not(any(target_os = "macos", target_os = "linux"))
))]
compile_error!(
    "ripht's build, serve, and runtime-bundle features require macOS or Linux; Windows uses static-php-cli's prebuilt binaries"
);

#[cfg(feature = "app")]
pub use app::App;

#[cfg(feature = "app")]
pub use ripht_app::RiphtConfig;

#[cfg(feature = "app")]
pub use ripht_app::ApplicationPlan;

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
pub use ripht_app::Environment;

#[cfg(feature = "app")]
pub mod app;

/// Typed application and host configuration with per-key provenance.
#[cfg(feature = "app")]
pub mod config {
    pub use ripht_app::{
        ConfigBuilder, ConfigDirectory, ConfigError, ConfigKey, ConfigOrigin, ConfigOverrides,
        ConfigSource, ConfigSourceSite, PhpSelection, RiphtConfig, SourceLocation,
    };
}

/// Stable immutable environment values, provenance, and diagnostics.
#[cfg(feature = "env")]
pub mod environment {
    pub use ripht_app::{
        EnvironmentBuildError, EnvironmentEntry, EnvironmentInputError, EnvironmentIssue,
        EnvironmentIssueKind, EnvironmentIssueSeverity, EnvironmentKey, EnvironmentSource,
        EnvironmentSourceSite, EnvironmentValue, VarError,
    };
}

/// Stable typed PHP source records and queries.
#[cfg(feature = "ast")]
pub mod ast {
    pub use ripht_php_ast::{
        CodeNodeRecord, DeclarationQuery, DeclarationQueryPayload, DeclarationRecord,
        DiagnosticLocation, DiagnosticLocationError, DiagnosticProvenance, DiagnosticRecord,
        DiagnosticRecordError, DiagnosticRecordField, DiagnosticSeverity, DiagnosticSource,
        DiagnosticSpan, InvalidRootReason, NodeQuery, NodeQueryPayload, ParseErrorRecord,
        ParsePayload, ProjectIndexPayload, ReferenceQuery, ReferenceQueryPayload, ReferenceRecord,
        SignatureParameterRecord, SourceError, SourceFactQuery, SourceFactQueryPayload,
        SourceFactRecord, SourceFileIdentityRecord, SourceFileRecord, SourceInputError,
        SourceMetadata, SpanRecord, TokenQuery, TokenQueryPayload, TokenRecord, TypeQuery,
        TypeQueryPayload, TypeQueryWarningRecord, TypeRecord,
    };

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub use ripht_php_ast::ProjectIndex;
}

#[cfg(feature = "run")]
pub mod execution {
    //! Stable request, result, and execution-fact values.

    pub use ripht_php_sapi::{
        AbortReason, CliCommand, CliLineAction, CliRequest, CliRequestError, ExecutionContext,
        ExecutionError, ExecutionMessage, ExecutionReport, ExecutionResult, FunctionTrace,
        InvalidMethod, Method, PHP_VERSION, ResponseHeader, SyslogLevel, TraceContext, TraceNode,
        WebRequest, WebRequestError, from_http_parts, from_http_request,
    };
}

pub mod alloc;

/// PHP CLI command parsing with byte-preserving operands and program arguments.
#[cfg(feature = "run")]
pub mod command;

mod error;

#[cfg(all(feature = "app", feature = "native-functions"))]
mod native_function;

#[cfg(all(feature = "app", feature = "native-functions"))]
pub use native_function::{NativeFunction, NativeFunctionError};

#[cfg(feature = "native-functions")]
pub use ripht_php_sapi::native::{PhpException, PhpValue};

#[cfg(feature = "serve")]
mod serve;

#[cfg(any(feature = "serve", feature = "native-functions"))]
mod process_env;

#[cfg(feature = "serve")]
pub use serve::{
    AppServer, ApplicationWorkerError, ApplicationWorkerErrorKind, DevelopmentServer,
    ListenAddress, RunningServer, ServeBuilder, ServeError, ServeErrorKind, ServerControl,
    WorkerSource, is_development_worker, is_worker_process, run_application_worker,
    run_application_worker_with, serve,
};

/// Linked worker dispatch for applications with an async entrypoint.
#[cfg(feature = "serve")]
pub mod worker {
    pub use crate::serve::dispatch;
    #[cfg(feature = "native-functions")]
    pub use crate::serve::dispatch_with;
}

#[cfg(all(
    feature = "serve",
    feature = "native-functions",
    any(target_os = "linux", target_os = "macos")
))]
pub use serve::{
    run_application_worker_in, run_application_worker_in_with_php_binary, run_development_worker_in,
};

#[cfg(feature = "serve")]
pub use ripht_host::{
    PoolConfig, PoolConfigBuilder, PoolConfigError, RestartPolicy, ShutdownOutcome, ShutdownPhase,
    ShutdownRequest, ShutdownRequestBuilder, ShutdownRequestError, TraceSelection, WorkerCount,
};

#[cfg(feature = "runtime-bundle")]
pub use ripht_host::{RuntimeBundle, RuntimeBundleError};

/// Execute one PHP request and collect its buffered result.
///
/// Configure the engine through [`Engine::configure`] before this call when
/// custom startup settings are needed. Execution starts the engine on demand.
/// For streaming output, lifecycle hooks, and response sinks, use the [`Engine`]
/// namespace methods directly.
///
/// # Errors
///
/// Returns [`Error::ConcurrentEntry`] when another caller is inside
/// PHP. Other SAPI execution failures retain their typed source error.
#[cfg(feature = "run")]
pub fn run(context: execution::ExecutionContext) -> Result<execution::ExecutionResult> {
    Engine::execute(context).map_err(Error::from)
}

#[cfg(feature = "runtime")]
pub mod runtime {
    //! Stable provider-neutral PHP runtime identity and profile values.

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

/// Provider-neutral inputs and immutable records for reproducible static PHP runtime construction.
///
/// The application bundle values (`ApplicationBundle`, `ApplicationBundleBuilder`,
/// `ApplicationBundleId`, `ApplicationManifest`, `ApplicationBundleLimits`) describe
/// an application's file tree. They are unrelated to `ripht::RuntimeBundle`, which is a
/// validated PHP runtime generation.
#[cfg(feature = "build")]
pub mod build {
    #[cfg(unix)]
    pub use ripht_build::{
        PathRefusal, RuntimeGenerationTree, TreeIdentityError, TreeLimit, UnarchivableReason,
        UnsupportedKind,
    };

    pub use ripht_build::{
        APPLICATION_BUNDLE_SCHEMA, APPLICATION_MANIFEST_MEMBER, ApplicationBundle,
        ApplicationBundleBuilder, ApplicationBundleError, ApplicationBundleId,
        ApplicationBundleIdError, ApplicationBundleLimits, ApplicationManifest, BuildSapi,
        PackageSourcePolicy, PhpConfigurationLayout, RESOLVED_BUILD_LOCK_SCHEMA_VERSION,
        RUNTIME_RECIPE_SCHEMA_VERSION, ResolvedArtifact, ResolvedArtifactKind,
        ResolvedArtifactRepresentation, ReviewedProviderAcquisitionTools, ReviewedProviderCache,
        ReviewedProviderError, ReviewedStaticPhpCliProvider, RuntimeBuildLock,
        RuntimeBuildLockCreateError, RuntimeBuildLockError, RuntimeBuildLockJsonError,
        RuntimeBuildLockProfileError, RuntimeBuildLockRecipeError, RuntimeBuildName,
        RuntimeBuildNameError, RuntimeBuildSelection, RuntimeCurrentPointer, RuntimeGcKeepReason,
        RuntimeGcKept, RuntimeGcLeftover, RuntimeGcLeftoverOutcome, RuntimeGcReport,
        RuntimeGenerationEntry, RuntimeGenerationId, RuntimeGenerationIdError,
        RuntimeGenerationSelector, RuntimeGenerationSelectorError, RuntimeGenerationState,
        RuntimeGenerationVerification, RuntimeRecipe, RuntimeRecipeBuilder, RuntimeRecipeError,
        RuntimeRecipeJsonError, RuntimeSelectDisposition, RuntimeSelectOutcome,
        RuntimeStoreListing, SourceOverride, StaticPhpCliBootstrapError,
        StaticPhpCliBootstrapExecution, StaticPhpCliBootstrapOutput,
        acquire_reviewed_static_php_cli_provider, reviewed_static_php_cli_provider,
    };
}

#[cfg(feature = "process")]
pub mod process {
    //! Stable process identity, observation, signaling, and Process Events.
    //!
    //! Process Events is a kernel-backed way to wait on process exits, work
    //! notifications, signals, and deadlines from one synchronous, thread-bound
    //! owner ([`ProcessEventWait`]), woken across a fork by a shareable
    //! [`WakeSender`]. Facts arrive as a nonempty [`EventBatch`] of
    //! [`ProcessEvent`]s. It carries opaque tokens only — no raw file
    //! descriptor, pid, or pointer crosses this surface.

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

/// Backend-neutral terminal facts, events, and restoration.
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

/// Stable immutable facts observed by a PHP host.
#[cfg(feature = "serve")]
pub mod host {
    pub use ripht_host::{
        ControlSnapshot, FactReceiveError, FactSubscriber, HostFact, HostSnapshot,
        HostSnapshotChange, HostSnapshotCursor, HostSnapshotState, HostSnapshotUnavailable,
        PhpAbortReason, PhpExecutionMessage, PhpExecutionReport, PhpMessageLevel, PhpShutdownState,
        PhpTrace, PhpTraceNode, RequestCompletion, RequestId, RequestOutcome, RequestRoute,
        RequestTrace, ShutdownPhase, WorkerExit, WorkerIdentity, WorkerState, WorkerStatus,
    };

    #[cfg(unix)]
    pub use ripht_host::managed_service::{
        ManagedServiceExit, ManagedServiceOutcome, ManagedServiceReadiness, ManagedServiceRefusal,
    };
}

#[cfg(feature = "extension")]
pub mod extension;

/// Lower-level capabilities for hosts that need to compose Ripht directly.
pub mod advanced {
    /// Filesystem observation, batching, and content identity.
    #[cfg(feature = "watch")]
    pub mod watch {
        pub use ripht_host::watch::{
            ContentFingerprint, FilesystemEvent, FilesystemKind, FilesystemWatcher, WatchBatch,
            WatchBatcher, WatchChange, WatchChangeKind, WatchError, WatchMode, relative_watch_path,
        };

        #[cfg(unix)]
        pub use ripht_host::watch::DirectoryIdentity;
    }

    /// Caller-ordered environment resolution, selection, and redaction.
    #[cfg(feature = "env")]
    pub mod environment {
        pub use ripht_app::{
            DotenvFile, DuplicateKeyPolicy, EnvironmentBuilder, EnvironmentPattern,
            EnvironmentSelection, EnvironmentView, Redactor,
        };
    }

    /// Configurable source indexing, structural policy, and compatibility adapters.
    #[cfg(feature = "ast")]
    pub mod ast {
        pub use ripht_php_ast::{
            JsonSourceAdapter, ProjectSourcePolicy, SourceEngine, SourceEngineBuilder,
            SourceFactPolicy, SourceRequest, dispatch_query_json, error_json,
            final_expression_range,
        };

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        pub use ripht_php_ast::{project_php_files, project_watch_directories};
    }

    /// Caller-defined Composer lookup and structural entrypoint discovery.
    #[cfg(feature = "app")]
    pub mod app {
        /// Combines a discovered application, environment, and runtime identity for an advanced host.
        pub fn plan(
            app: crate::App,
            environment: crate::Environment,
            runtime: crate::app::RuntimeIdentity,
        ) -> core::result::Result<crate::ApplicationPlan, crate::app::PlanError> {
            app.into_plan(environment, runtime)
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
            AdapterError, BufferedResponseSink, ExecutionControl, ExecutionHooks, ExecutionOptions,
            Executor, IniDirectiveError, MAX_TRACE_NODES, MAX_TRACE_PATTERNS, NoOpHooks,
            OutputAction, PHP_VERSION_ID, PhpSapiAdapter, ResponseSink, SapiConfig, SapiError,
            SinkResult, StreamingCallback, StreamingResponseSink, TraceError, TracePatterns,
            validate_ini_directive,
        };

        /// Native PHP function registration through the host's SAPI config.
        #[cfg(feature = "native-functions")]
        pub use ripht_php_sapi::native;
    }

    /// Capability registries handed to extensions while they register.
    ///
    /// Holds the registry handles (`HostRegistry`, `PhpRegistry`,
    /// `OffloadRegistry` with its `OffloadJob`, and `DuplexRegistry` with the
    /// `DuplexSocket` a handler receives), the
    /// types extension routes and functions are written with (`MountPrefix`,
    /// `Router`, `routing`), the functions that give a consumer that owns its
    /// worker or its `ServerBuilder` what the registrations produced
    /// (`native_functions`, `owned_native_functions`, `route_mounts`,
    /// `worker_fingerprint`), and the
    /// opt-in `HostControlExtension`, which gives PHP typed host controls.
    #[cfg(feature = "extension")]
    pub mod extension {
        #[cfg(feature = "serve")]
        pub use crate::extension::host::{HostRegistry, route_mounts};

        pub use crate::extension::fingerprint::worker_fingerprint;

        // Advanced-tier only: the extension's behavior is written against the
        // worker crate's host port, so it stays off the stable `extension` module.
        #[cfg(all(feature = "serve", feature = "native-functions"))]
        pub use crate::extension::host_control::HostControlExtension;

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

        #[cfg(feature = "runtime-bundle")]
        pub use ripht_host::{RuntimeBundle, RuntimeBundleError};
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

        #[cfg(feature = "build")]
        pub use ripht_build::{
            GenerationLease, RuntimeGcOptions, RuntimeStore, RuntimeStoreError, RuntimeVerification,
        };

        #[cfg(all(feature = "build", unix))]
        pub use ripht_build::{
            RuntimeAssemblyError, RuntimeBuildError, RuntimeGenerationBuild, RuntimeGenerationTree,
        };

        #[cfg(feature = "build")]
        pub use ripht_build::{
            CapturedBuildTool, ProviderCommandCancellation, ProviderCommandExecution,
            ProviderCommandExecutionError, ProviderCommandOutcome, ProviderCommandOutput,
            ProviderCommandPlan, ProviderExecutableDisposition, ProviderExecutableError,
            ProviderExecutablePublication, ProviderOutputError, ProviderPlanError,
            ReviewedProviderAcquisitionTools, ReviewedProviderCache, ReviewedProviderError,
            ReviewedStaticPhpCliProvider, RuntimeActivationMode, RuntimeGenerationPublisher,
            RuntimeGenerationStage, RuntimeGenerationStore, RuntimePublicationDisposition,
            RuntimePublicationError, RuntimePublicationInputsError, RuntimePublicationOutcome,
            RuntimePublicationStoreError, StaticPhpCliBootstrapCancellation,
            StaticPhpCliBootstrapError, StaticPhpCliBootstrapExecution,
            StaticPhpCliBootstrapInputs, StaticPhpCliBootstrapOutput, StaticPhpCliBootstrapTools,
            StaticPhpCliBuildPlan, StaticPhpCliCommandFailure, StaticPhpCliLicenseError,
            StaticPhpCliOutput, StaticPhpCliOutputReadError, StaticPhpCliPlatformCommandFailure,
            StaticPhpCliPlatformError, StaticPhpCliPlatformExecution, StaticPhpCliPlatformInputs,
            StaticPhpCliPlatformTools, StaticPhpCliPrefix, StaticPhpCliPrefixActivation,
            StaticPhpCliPrefixActivationError, StaticPhpCliPrefixBackup, StaticPhpCliPrefixError,
            StaticPhpCliPrefixIdentity, StaticPhpCliProbeExecution, StaticPhpCliProvider,
            acquire_reviewed_static_php_cli_provider, activate_static_php_cli_prefix,
            bootstrap_reviewed_static_php_cli_provider, collect_static_php_cli_platform_inputs,
            ingest_static_php_cli_licenses, materialize_static_php_cli_prefix,
            materialize_static_php_cli_prefix_with_execution, read_static_php_cli_output,
            render_static_php_cli_craft, reuse_reviewed_static_php_cli_provider,
            reviewed_static_php_cli_provider, source_build_lock, static_php_cli_execution_target,
            validate_runtime_publication_inputs,
        };

        #[cfg(all(feature = "build", target_os = "macos"))]
        pub use ripht_build::resolve_macos_developer_tool;

        #[cfg(any(feature = "build-contract", feature = "runtime-bundle"))]
        pub use ripht_runtime_manifest::{
            GenerateError, LINK_OWNER_ENV, LINK_PLAN, LINUX_REQUIRED_LINK_DIRECTIVES,
            LinkPlanArchive, LinkPlanInput, LinkPlanOutput, LinkPlanPlatformInputs,
            LinkPlanSourceInputs, LinkPlanTarget, MACOS_REQUIRED_LINK_DIRECTIVES, PHP_CONFIG,
            PHP_MIN_VERSION_ID, PHP_PREFIX_ENV, PHP_SECURITY_FLOOR, PHP_VERSION_ENV,
            PHP_VERSION_ID_CEILING, PHP_VERSION_SELECTORS, PhpConfigQueryError, PhpPrefix,
            PhpRelease, PhpReleaseError, PhpVersionSelectionError, PrefixCandidates,
            PrefixReleaseError, PrefixSelectionError, PrefixValidationError, REQUIRED_PHP_HEADERS,
            StagedLinkPlan, StaticPhpLinkOwner, ValidatedLinkPlan, cargo_plan,
            cargo_plan_from_bytes, check_php_release, check_prefix_release,
            complete_generated_platform_directives, derive_link_plan, docs_rs_enabled,
            fallback_prefixes, generate_link_plan, inspect_link_plan, inspect_link_plan_from_bytes,
            invalid_prefix_message, link_plan_input, missing_prefix_message, php_include_dir,
            php_version, prefix_candidates, propagating_directive, query_libs, sapi_shim_defines,
            security_floor, select_php_prefix, selected_prefix_message, staged_link_plan,
            staged_link_plan_entry, validate_runtime_prefix, validate_static_runtime_contract,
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
        pub use crate::serve::{
            ApplicationWorkerInit, ConfiguredServeBuilder, DevelopmentWorkerInit, serve_directory,
        };
        pub use ripht_host::{
            AdmissionError, CompletionAction, ConnectionMetadata, ControlError, ControlSnapshot,
            DeadlineError, DynamicRequest, ExitAction, FactChannelError, FactPublishOutcome,
            FactPublisher, FactReceiveError, FactSubscriber, ForwardedHeader, HOST_FACT_CAPACITY,
            HiddenFiles, HostControl, HostFact, HostRouterConfig, HostRouterConfigError,
            HostRuntime, HostSnapshotChange, HostSnapshotUnavailable, Job, Lease,
            MAX_FACT_CAPACITY, MountPrefix, MountPrefixError, PhaseDeadline, PhpAbortReason,
            PhpExecutionMessage, PhpExecutionReport, PhpMessageLevel, PhpPlan, PhpRequestPayload,
            PhpResponseEvent, PhpShutdownState, PhpTrace, PhpTraceNode, PoolBuildError, PoolConfig,
            PoolConfigBuilder, PoolConfigError, PoolError, PrecompressedEncoding, ProxyNetwork,
            ProxyNetworkError, PublicRoot, RequestProjectionError, ResolverBuildError,
            ResolverConfig, RestartPolicy, RouteMount, RouteMountError, RunningServer,
            RuntimeAdapter, ServeError, ServeMode, ServePlan, ServeRequest, ServeResolver,
            ServerBuilder, ServerControl, SharedHostRuntime, ShutdownOutcome, ShutdownPhase,
            ShutdownRequest, ShutdownRequestBuilder, ShutdownRequestError, StaticFileError,
            StaticPlan, StatusBody, SymlinkPolicy, TimeoutPhase, TraceSelection, TrustedProxies,
            WorkerControlAction, WorkerCount, WorkerExit, WorkerIdentity as WorkerIdentityFacts,
            WorkerMemoryPolicy, WorkerMemoryPolicyError, WorkerPool, WorkerProtocolError,
            WorkerRequestControl, WorkerState, WorkerStatus, fact_channel, host_router,
            project_request, serve_router, static_response,
        };

        /// Generic child-service lifecycle.
        #[cfg(unix)]
        pub mod managed_service {
            pub use ripht_host::managed_service::{
                ManagedService, ManagedServiceCleanup, ManagedServiceCleanupCompletion,
                ManagedServiceCleanupError, ManagedServiceCompletion, ManagedServiceConfig,
                ManagedServiceControlError, ManagedServiceController, ManagedServiceDrain,
                ManagedServiceExit, ManagedServiceFailureGuard, ManagedServiceHealth,
                ManagedServiceLaunchError, ManagedServiceOutcome, ManagedServicePhase,
                ManagedServiceReadiness, ManagedServiceRefusal, ManagedServiceStatus,
                ManagedServiceStop, ManagedServiceWait, ManagedServiceWaitError,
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

/// Opt-in implementation APIs for native hosts that reach below the facade.
pub mod internals {
    /// PHP engine implementation APIs.
    #[cfg(feature = "native-functions")]
    pub mod php {
        pub use ripht_php_sapi::native;
    }

    /// Process-event implementation APIs behind the `private-process-events` feature.
    #[cfg(feature = "private-process-events")]
    pub mod process_events {
        pub use ripht_host::process::{capabilities, events};
    }
}
