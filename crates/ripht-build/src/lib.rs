#![warn(missing_docs)]

//! Reproducible construction of static PHP runtimes.
//!
//! This crate owns construction inputs and provider execution, and the
//! deterministic [`ApplicationBundle`] archive of an application's file tree
//! with its content-addressed [`ApplicationCache`]. Product configuration
//! remains with the consumer.

mod application_bundle;
mod build_lock;
mod directory_sync;
mod platform;
mod provider;
mod provider_bootstrap;
mod provider_catalog;
mod publication;
mod recipe;
mod rename_noreplace;
mod spc_license;
mod spc_output;
mod spc_prefix;
// The runtime store module does not consume it yet, so part of it is
// unreferenced outside its tests.
#[cfg(unix)]
#[allow(dead_code, unused_imports)]
mod tree_identity;

pub use application_bundle::{
    APPLICATION_BUNDLE_SCHEMA, APPLICATION_MANIFEST_MEMBER, ApplicationBundle,
    ApplicationBundleBuilder, ApplicationBundleError, ApplicationBundleId,
    ApplicationBundleIdError, ApplicationBundleLimits, ApplicationCache, ApplicationManifest,
    ExtractedApplication, ExtractionDisposition,
};
pub use build_lock::{
    RESOLVED_BUILD_LOCK_SCHEMA_VERSION, ResolvedArtifact, ResolvedArtifactKind,
    ResolvedArtifactRepresentation, RuntimeBuildLock, RuntimeBuildLockCreateError,
    RuntimeBuildLockError, RuntimeBuildLockJsonError, RuntimeBuildLockProfileError,
    RuntimeBuildLockRecipeError,
};
#[cfg(target_os = "macos")]
pub use platform::resolve_macos_developer_tool;
pub use platform::{
    CapturedBuildTool, StaticPhpCliPlatformCommandFailure, StaticPhpCliPlatformError,
    StaticPhpCliPlatformExecution, StaticPhpCliPlatformTools,
    collect_static_php_cli_platform_inputs,
};
pub use provider::{
    ProviderCommandCancellation, ProviderCommandExecution, ProviderCommandExecutionError,
    ProviderCommandOutcome, ProviderCommandOutput, ProviderCommandPlan, ProviderExecutableError,
    ProviderOutputError, ProviderPlanError, StaticPhpCliBuildPlan, StaticPhpCliOutput,
    StaticPhpCliProvider, static_php_cli_execution_target,
};
pub use provider_bootstrap::{
    ProviderExecutableDisposition, ProviderExecutablePublication, ReviewedProviderAcquisitionTools,
    ReviewedProviderCache, StaticPhpCliBootstrapCancellation, StaticPhpCliBootstrapError,
    StaticPhpCliBootstrapExecution, StaticPhpCliBootstrapInputs, StaticPhpCliBootstrapOutput,
    StaticPhpCliBootstrapTools, StaticPhpCliCommandFailure,
    acquire_reviewed_static_php_cli_provider, bootstrap_reviewed_static_php_cli_provider,
    reuse_reviewed_static_php_cli_provider,
};
pub use provider_catalog::{
    ReviewedProviderError, ReviewedStaticPhpCliProvider, reviewed_static_php_cli_provider,
};
pub use publication::{
    RuntimeActivationMode, RuntimeGenerationId, RuntimeGenerationIdError,
    RuntimeGenerationPublisher, RuntimeGenerationStage, RuntimeGenerationStore,
    RuntimePublicationDisposition, RuntimePublicationError, RuntimePublicationInputsError,
    RuntimePublicationOutcome, RuntimePublicationStoreError, validate_runtime_publication_inputs,
};
pub use recipe::{
    BuildSapi, PackageSourcePolicy, PhpConfigurationLayout, RUNTIME_RECIPE_SCHEMA_VERSION,
    RuntimeRecipe, RuntimeRecipeBuilder, RuntimeRecipeError, RuntimeRecipeJsonError,
    SourceOverride,
};
pub use spc_license::{StaticPhpCliLicenseError, ingest_static_php_cli_licenses};
pub use spc_output::{StaticPhpCliOutputReadError, read_static_php_cli_output};
pub use spc_prefix::{
    StaticPhpCliPlatformInputs, StaticPhpCliPrefix, StaticPhpCliPrefixActivation,
    StaticPhpCliPrefixActivationError, StaticPhpCliPrefixBackup, StaticPhpCliPrefixError,
    StaticPhpCliPrefixIdentity, StaticPhpCliProbeExecution, activate_static_php_cli_prefix,
    materialize_static_php_cli_prefix, materialize_static_php_cli_prefix_with_execution,
};
#[cfg(unix)]
pub use tree_identity::{
    PathRefusal, TreeIdentityError, TreeLimit, UnarchivableReason, UnsupportedKind,
};
