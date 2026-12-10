#[cfg(feature = "run")]
#[test]
fn engine_and_execution_types_are_available_from_the_facade() {
    fn accepts_engine(_: &ripht::Engine) {}
    fn accepts_result(_: ripht::execution::ExecutionResult) {}
    fn accepts_error(_: ripht::execution::ExecutionError) {}
    fn accepts_invalid_method(_: ripht::execution::InvalidMethod) {}
    fn accepts_config(_: ripht::advanced::execution::SapiConfig) {}

    let _ = accepts_engine;
    let _ = accepts_result;
    let _ = accepts_error;
    let _ = accepts_invalid_method;
    let _ = accepts_config;
}

#[cfg(all(feature = "ast", any(target_os = "linux", target_os = "macos")))]
#[test]
fn source_intelligence_types_are_available_from_the_facade() {
    fn accepts_engine(_: ripht::SourceEngine) {}
    fn accepts_index(_: ripht::ast::ProjectIndex) {}
    fn accepts_query(_: ripht::ast::TypeQuery) {}
    fn accepts_policy(_: ripht::advanced::ast::SourceFactPolicy) {}
    fn accepts_json(_: ripht::advanced::ast::JsonSourceAdapter<'_>) {}

    let _ = accepts_engine;
    let _ = accepts_index;
    let _ = accepts_query;
    let _ = accepts_policy;
    let _ = accepts_json;
}

#[cfg(feature = "env")]
#[test]
fn environment_types_are_available_from_the_facade() {
    fn accepts_environment(_: ripht::Environment) {}
    fn accepts_stable(
        _: ripht::environment::EnvironmentEntry,
        _: ripht::environment::EnvironmentIssue,
        _: ripht::environment::EnvironmentInputError,
    ) {
    }
    fn accepts_advanced(
        _: ripht::advanced::environment::EnvironmentBuilder,
        _: ripht::advanced::environment::EnvironmentSelection,
        _: ripht::advanced::environment::Redactor,
    ) {
    }

    let _ = accepts_environment;
    let _ = accepts_stable;
    let _ = accepts_advanced;
}

#[cfg(feature = "app")]
#[test]
fn application_plan_is_available_from_the_facade() {
    fn accepts_plan(_: ripht::ApplicationPlan) {}
    fn accepts_identity(_: ripht::app::RuntimeIdentity, _: ripht::app::SourceIdentity) {}
    fn accepts_error(_: ripht::app::PlanError) {}

    let _ = accepts_plan;
    let _ = accepts_identity;
    let _ = accepts_error;
}

#[cfg(feature = "app")]
#[test]
fn typed_configuration_is_available_from_the_facade() {
    fn accepts_config(_: ripht::config::RiphtConfig) {}
    fn accepts_builder(_: ripht::config::ConfigBuilder) {}
    fn accepts_error(_: ripht::config::ConfigError) {}

    let _ = accepts_config;
    let _ = accepts_builder;
    let _ = accepts_error;
}

#[cfg(all(
    feature = "app",
    feature = "ast",
    any(target_os = "linux", target_os = "macos")
))]
#[test]
fn indexed_source_identity_attaches_to_application_plan() {
    use std::num::NonZeroUsize;
    use std::path::Path;

    use ripht::Environment;
    use ripht::app::{RuntimeIdentity, SourceIdentity};
    use ripht::{App, SourceEngine};

    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/project");
    let app = App::discover(&fixture).expect("project discovery");
    let root = app.descriptor().root().clone();
    let engine = SourceEngine::builder()
        .worker_count(NonZeroUsize::MIN)
        .build()
        .expect("source engine");
    let index = engine
        .index(
            root.path(),
            false,
            Some(app.descriptor().fingerprint().as_str()),
        )
        .expect("source index");
    let source = SourceIdentity::from_blake3(root, index.fingerprint(), index.generation())
        .expect("source identity");
    let runtime = RuntimeIdentity::new(
        "8.5",
        "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
    )
    .expect("runtime fixture");
    let plan = ripht::advanced::app::plan(
        app,
        Environment::builder().build().expect("environment"),
        runtime,
    )
    .expect("application plan")
    .with_source(source)
    .expect("application plan");

    assert_eq!(
        plan.source().expect("source identity").fingerprint(),
        format!("blake3:{}", index.fingerprint())
    );
    assert_eq!(
        plan.source().expect("source identity").generation(),
        index.generation()
    );
}

#[cfg(feature = "runtime")]
#[test]
fn runtime_types_are_available_from_the_facade() {
    fn accepts_manifest(_: ripht::runtime::RuntimeProfileMetadata) {}
    fn accepts_error(_: ripht::runtime::RuntimeProfileError) {}

    let _ = accepts_manifest;
    let _ = accepts_error;
}

#[cfg(feature = "terminal")]
#[test]
fn terminal_types_are_available_from_the_facade() {
    fn accepts_event(_: ripht::terminal::TerminalEvent) {}
    fn accepts_facts(_: ripht::terminal::TerminalFacts) {}
    fn accepts_key(_: ripht::terminal::TerminalKeyEvent) {}
    fn accepts_mouse(_: ripht::terminal::TerminalMouseEvent) {}
    fn accepts_config(_: ripht::terminal::TerminalInputConfig) {}
    fn accepts_input_error(_: ripht::terminal::TerminalInputError) {}
    fn accepts_state(_: ripht::terminal::TerminalInputState) {}
    fn accepts_publish_error(_: ripht::terminal::PublishError) {}

    #[cfg(any(unix, windows))]
    fn accepts_input(_: ripht::terminal::TerminalInput) {}

    let _ = accepts_event;
    let _ = accepts_facts;
    let _ = accepts_key;
    let _ = accepts_mouse;
    let _ = accepts_config;
    let _ = accepts_input_error;
    let _ = accepts_state;
    let _ = accepts_publish_error;

    #[cfg(any(unix, windows))]
    let _ = accepts_input;
}

#[cfg(feature = "serve")]
#[test]
fn serving_and_worker_types_are_available_from_the_facade() {
    #[derive(Clone, serde::Serialize)]
    struct TestInit;

    fn worker_sapi_config() -> ripht::advanced::execution::SapiConfig {
        ripht::advanced::execution::SapiConfig::new()
            .function_tracing(ripht::advanced::serve::worker::trace_observer_requested())
    }
    fn accepts_host(_: ripht::host::HostSnapshot) {}
    fn accepts_host_query(
        _: ripht::advanced::serve::HostSnapshotChange,
        _: ripht::advanced::serve::HostSnapshotUnavailable,
    ) {
    }
    fn accepts_host_facts(
        _: ripht::host::HostSnapshotCursor,
        _: ripht::host::RequestCompletion,
        _: ripht::host::RequestTrace,
        _: ripht::host::WorkerStatus,
        _: ripht::host::WorkerIdentity,
        _: ripht::host::ShutdownPhase,
    ) {
    }
    fn accepts_process(
        _: ripht::process::ProcessIdentity,
        _: ripht::process::ProcessSample,
        _: ripht::process::ProcessSignal,
        _: ripht::process::ProcessTopology,
    ) {
    }
    fn accepts_service(_: ripht::advanced::serve::managed_service::ManagedServiceStatus) {}
    fn accepts_worker(_: ripht::advanced::serve::worker::WorkerEngine) {}
    fn accepts_host_support(
        _: ripht::advanced::serve::PoolConfigError,
        _: ripht::advanced::serve::ConnectionMetadata,
        _: ripht::advanced::serve::WorkerIdentityFacts,
        _: ripht::advanced::serve::WorkerControlAction,
        _: ripht::advanced::serve::WorkerProtocolError,
    ) {
    }
    fn accepts_host_runtime_support(
        _: ripht::advanced::runtime::WorkerRuntimeIdentity,
        _: ripht::advanced::runtime::WorkerRuntimeIdentityError,
        _: ripht::advanced::serve::PhpTrace,
        _: ripht::advanced::serve::PhpTraceNode,
    ) {
    }
    fn accepts_worker_errors(
        _: ripht::advanced::serve::worker::WorkerError,
        _: ripht::advanced::serve::worker::WorkerInputError,
        _: ripht::advanced::serve::worker::WorkerResponseError,
    ) {
    }
    fn accepts_stable_server(
        _: ripht::ServeBuilder,
        _: ripht::RunningServer,
        _: ripht::ServerControl,
        _: ripht::ServeError,
        _: ripht::ApplicationWorkerError,
        _: ripht::ApplicationWorkerErrorKind,
        _: ripht::ServeErrorKind,
    ) {
    }
    fn accepts_stable_server_policy(
        _: ripht::PoolConfig,
        _: ripht::ShutdownRequest,
        _: ripht::ShutdownOutcome,
        _: ripht::ShutdownPhase,
        _: ripht::TraceSelection,
    ) {
    }
    fn accepts_advanced_server<I, F, A>(
        _: ripht::advanced::serve::ServerBuilder<I, F, A>,
        _: ripht::advanced::serve::ConfiguredServeBuilder<I>,
        _: ripht::advanced::serve::RunningServer,
        _: ripht::advanced::serve::ServeError,
    ) {
    }
    fn accepts_advanced_mounts(
        _: ripht::advanced::serve::MountPrefix,
        _: ripht::advanced::serve::MountPrefixError,
        _: ripht::advanced::serve::RouteMount,
        _: ripht::advanced::serve::RouteMountError,
        _: ripht::advanced::extension::MountPrefix,
        _: ripht::advanced::extension::MountPrefixError,
    ) {
    }

    let _ = accepts_host;
    let _ = accepts_host_query;
    let _ = accepts_host_facts;
    let _ = worker_sapi_config;
    let _ = accepts_process;
    let _ = accepts_service;
    let _ = accepts_worker;
    let _ = accepts_host_support;
    let _ = accepts_host_runtime_support;
    let _ = accepts_worker_errors;
    let _ = accepts_stable_server;
    let _ = accepts_stable_server_policy;
    let _ = accepts_advanced_mounts;
    let _ = accepts_advanced_server::<(), fn() -> (), ()>;
    let _ = TestInit;
    let _ = ripht::is_worker_process as fn() -> bool;
    let _ = ripht::run_application_worker as fn() -> Result<(), ripht::ApplicationWorkerError>;
}

#[cfg(all(feature = "serve", unix))]
#[test]
fn unix_service_types_are_available_from_the_facade() {
    fn accepts_failure(_: ripht::advanced::process::failure::FailureNotice) {}
    fn accepts_endpoint(_: ripht::advanced::serve::service_endpoint::Snapshot) {}
    fn accepts_wait(_: ripht::advanced::serve::child_output::ThreadWait) {}
    fn accepts_managed_service_support(
        _: ripht::advanced::serve::managed_service::ManagedServiceCleanupCompletion,
        _: ripht::advanced::serve::managed_service::ManagedServiceCleanupError,
        _: ripht::advanced::serve::managed_service::ManagedServiceCompletion,
        _: ripht::advanced::serve::managed_service::ManagedServiceExit,
        _: ripht::advanced::serve::managed_service::ManagedServiceHealth,
    ) {
    }
    fn accepts_managed_service_outcomes(
        _: ripht::advanced::serve::managed_service::ManagedServiceLaunchError,
        _: ripht::advanced::serve::managed_service::ManagedServicePhase,
        _: ripht::advanced::serve::managed_service::ManagedServiceRefusal,
        _: ripht::advanced::serve::managed_service::ManagedServiceWaitError,
    ) {
    }
    fn accepts_process_launch(_: ripht::advanced::process::ProcessLaunch) {}
    fn accepts_endpoint_support(
        _: ripht::advanced::serve::service_endpoint::EndpointError,
        _: ripht::advanced::serve::service_endpoint::EndpointReservation,
        _: ripht::advanced::serve::service_endpoint::Outcome,
    ) {
    }
    fn assert_wait_output<F>()
    where
        F: std::future::Future<
                Output = Result<
                    ripht::advanced::serve::managed_service::ManagedServiceCompletion,
                    ripht::advanced::serve::managed_service::ManagedServiceWaitError,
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
    let _ = assert_wait_output::<ripht::advanced::serve::managed_service::ManagedServiceWait>;
}

#[cfg(feature = "runtime-bundle")]
#[test]
fn bundle_types_are_available_from_the_advanced_modules() {
    fn accepts_bundle(_: ripht::advanced::runtime::RuntimeBundle) {}
    fn accepts_link_plan(_: ripht::advanced::build::LinkPlanOutput) {}
    fn accepts_bundle_support(
        _: ripht::advanced::build::GenerateError,
        _: ripht::advanced::runtime::WorkerCommand,
        _: ripht::advanced::runtime::RuntimeError,
        _: ripht::advanced::runtime::WorkerRuntimeIdentity,
        _: ripht::advanced::runtime::WorkerRuntimeIdentityError,
    ) {
    }

    let _ = accepts_bundle;
    let _ = accepts_link_plan;
    let _ = accepts_bundle_support;
}

#[cfg(feature = "build")]
#[test]
fn application_bundle_types_are_available_from_the_facade() {
    fn accepts_values(
        _: ripht::build::ApplicationBundle,
        _: ripht::build::ApplicationBundleBuilder,
        _: ripht::build::ApplicationBundleError,
        _: ripht::build::ApplicationBundleId,
        _: ripht::build::ApplicationBundleIdError,
        _: ripht::build::ApplicationBundleLimits,
        _: ripht::build::ApplicationManifest,
    ) {
    }
    fn accepts_extractor(
        _: ripht::advanced::build::ApplicationCache,
        _: ripht::advanced::build::ExtractedApplication,
        _: ripht::advanced::build::ExtractionDisposition,
    ) {
    }

    let _ = accepts_values;
    let _ = accepts_extractor;
}

#[cfg(feature = "build")]
#[test]
fn runtime_store_types_are_available_from_the_facade() {
    type Validator = fn(&std::path::Path) -> Result<(), std::io::Error>;

    fn accepts_read_values(
        _: ripht::build::RuntimeCurrentPointer,
        _: ripht::build::RuntimeGenerationEntry,
        _: ripht::build::RuntimeGenerationSelector,
        _: ripht::build::RuntimeGenerationSelectorError,
        _: ripht::build::RuntimeGenerationState,
        _: ripht::build::RuntimeGenerationVerification,
        _: ripht::build::RuntimeStoreListing,
    ) {
    }
    fn accepts_write_values(
        _: ripht::build::RuntimeGcKeepReason,
        _: ripht::build::RuntimeGcKept,
        _: ripht::build::RuntimeGcLeftover,
        _: ripht::build::RuntimeGcLeftoverOutcome,
        _: ripht::build::RuntimeGcReport,
        _: ripht::build::RuntimeSelectDisposition,
        _: ripht::build::RuntimeSelectOutcome,
    ) {
    }
    fn accepts_store(
        _: ripht::advanced::build::GenerationLease,
        _: ripht::advanced::build::RuntimeGcOptions,
        _: ripht::advanced::build::RuntimeStore<Validator>,
        _: ripht::advanced::build::RuntimeStoreError<std::io::Error>,
        _: ripht::advanced::build::RuntimeVerification,
    ) {
    }

    let _ = accepts_read_values;
    let _ = accepts_write_values;
    let _ = accepts_store;
}

/// A temporary directory removed on drop, even after it held a frozen generation.
///
/// A published generation is read-only, so `TempDir` cannot delete it and hides
/// that failure. Drop restores owner access to every directory, removes the tree,
/// and panics with the path when that fails, or reports it on stderr when the
/// thread is already panicking.
#[cfg(all(feature = "build", unix))]
struct TempDirectory(std::path::PathBuf);

#[cfg(all(feature = "build", unix))]
impl TempDirectory {
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

#[cfg(all(feature = "build", unix))]
impl Drop for TempDirectory {
    fn drop(&mut self) {
        fn thaw(path: &std::path::Path) -> std::io::Result<()> {
            use std::os::unix::fs::PermissionsExt;

            let metadata = std::fs::symlink_metadata(path)?;

            if !metadata.is_dir() {
                return Ok(());
            }

            let mut permissions = metadata.permissions();

            permissions.set_mode(permissions.mode() | 0o700);
            std::fs::set_permissions(path, permissions)?;

            for entry in std::fs::read_dir(path)? {
                thaw(&entry?.path())?;
            }

            Ok(())
        }

        let Err(error) = thaw(&self.0).and_then(|()| std::fs::remove_dir_all(&self.0)) else {
            return;
        };
        let leak = format!(
            "temporary directory {} was not removed: {error}",
            self.0.display()
        );

        if std::thread::panicking() {
            eprintln!("{leak}");
        } else {
            panic!("{leak}");
        }
    }
}

#[cfg(all(feature = "build", unix))]
#[test]
fn a_runtime_store_installs_selects_and_lists_through_facade_paths() {
    use ripht::advanced::build::{RuntimeStore, RuntimeVerification};
    use ripht::build::{RuntimeCurrentPointer, RuntimeGenerationSelector};

    let scratch = TempDirectory(tempfile::tempdir().expect("scratch").keep());
    let source = scratch.path().join("runtime");

    std::fs::create_dir_all(source.join("prefix")).expect("source tree");
    std::fs::write(source.join("prefix/libphp.a"), b"archive").expect("archive");

    let validator: fn(&std::path::Path) -> Result<(), std::io::Error> =
        |path| std::fs::metadata(path.join("prefix/libphp.a")).map(|_| ());
    let store = RuntimeStore::open(scratch.path().join("store"), validator).expect("store");
    let installed = store.install(&source, None).expect("install");
    let selector =
        RuntimeGenerationSelector::parse(&installed.generation.as_str()[..12]).expect("selector");

    store.select(&selector).expect("select");

    let listing = store.list(RuntimeVerification::Full).expect("list");

    assert_eq!(
        listing.current,
        RuntimeCurrentPointer::Selected(installed.generation)
    );
    assert_eq!(listing.generations.len(), 1);
}

#[cfg(all(feature = "build", unix))]
#[test]
fn an_application_bundle_round_trips_through_facade_paths() {
    use std::io::Cursor;
    use std::path::Path;

    use ripht::advanced::build::{ApplicationCache, ExtractionDisposition};
    use ripht::build::{ApplicationBundleBuilder, ApplicationBundleLimits};
    use ripht::runtime::PhpExtensionName;

    let limits = ApplicationBundleLimits {
        max_entries: 1_000,
        max_depth: 16,
        max_file_bytes: 1 << 20,
        max_total_bytes: 8 << 20,
    };
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/project");
    let cache_root = tempfile::tempdir().expect("cache root");
    let mut archive = Vec::new();
    let bundle = ApplicationBundleBuilder::new(&fixture, "public/index.php", limits)
        .php_extensions([PhpExtensionName::new("mbstring").expect("extension name")])
        .write_to(&mut archive)
        .expect("bundle");
    let cache = ApplicationCache::open(cache_root.path().join("cache"), limits).expect("cache");
    let extracted = cache.extract(Cursor::new(&archive)).expect("extraction");

    assert_eq!(extracted.id(), bundle.id());
    assert_eq!(extracted.disposition(), ExtractionDisposition::Published);
    assert!(extracted.root().join("public/index.php").is_file());
    cache
        .verify(extracted.id(), bundle.manifest())
        .expect("published tree matches its manifest");
}
