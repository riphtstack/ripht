#![warn(missing_docs)]

//! Reproducible construction of static PHP runtimes.
//!
//! This crate owns construction inputs and provider execution, the
//! content-addressed [`RuntimeStore`] of runtime generations, and the
//! deterministic [`ApplicationBundle`] archive of an application's file tree
//! with its content-addressed [`ApplicationCache`]. Product configuration
//! remains with the consumer.
//!
//! [`RuntimeStore::build`] turns a recipe and a finished provider run into a
//! generation, with a caller-supplied worker executable. It runs no provider.

mod application_bundle;
mod build_lock;
#[cfg(feature = "custom-build")]
mod craft;
mod directory_sync;
mod exec_descriptor;
mod platform;
mod provider;
mod provider_bootstrap;
mod provider_catalog;
// The store operations are Unix-only; other targets compile the typed
// `UnsupportedPlatform` paths and leave the rest unreferenced.
#[cfg_attr(not(unix), allow(dead_code))]
mod publication;
mod recipe;
mod rename_noreplace;
#[cfg(unix)]
mod runtime_build;
#[cfg(all(unix, feature = "custom-build"))]
mod spc_build;
mod spc_license;
mod spc_output;
mod spc_prefix;
#[cfg(all(unix, feature = "custom-build"))]
mod spc_source;
mod spc_stage;
#[cfg(unix)]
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
#[cfg(feature = "custom-build")]
pub use craft::{CraftImportError, ImportedCraft, import_static_php_cli_craft};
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
    StaticPhpCliProvider, render_static_php_cli_craft, source_build_lock,
    static_php_cli_execution_target,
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
    GenerationLease, RuntimeActivationMode, RuntimeBuildName, RuntimeBuildNameError,
    RuntimeBuildSelection, RuntimeCurrentPointer, RuntimeGcKeepReason, RuntimeGcKept,
    RuntimeGcLeftover, RuntimeGcLeftoverOutcome, RuntimeGcOptions, RuntimeGcReport,
    RuntimeGenerationEntry, RuntimeGenerationId, RuntimeGenerationIdError,
    RuntimeGenerationPublisher, RuntimeGenerationSelector, RuntimeGenerationSelectorError,
    RuntimeGenerationStage, RuntimeGenerationState, RuntimeGenerationStore,
    RuntimeGenerationVerification, RuntimePublicationDisposition, RuntimePublicationError,
    RuntimePublicationInputsError, RuntimePublicationOutcome, RuntimePublicationStoreError,
    RuntimeSelectDisposition, RuntimeSelectOutcome, RuntimeStore, RuntimeStoreError,
    RuntimeStoreListing, RuntimeVerification, validate_runtime_publication_inputs,
};
pub use recipe::{
    BuildSapi, PackageSourcePolicy, PhpConfigurationLayout, RUNTIME_RECIPE_SCHEMA_VERSION,
    RuntimeRecipe, RuntimeRecipeBuilder, RuntimeRecipeError, RuntimeRecipeJsonError,
    SourceOverride,
};
#[cfg(unix)]
pub use runtime_build::{
    RuntimeAssemblyError, RuntimeBuildError, RuntimeGenerationBuild, RuntimeGenerationTree,
};
#[cfg(all(unix, feature = "custom-build"))]
pub use spc_build::{StaticPhpCliSourceBuild, StaticPhpCliSourceBuildError};
pub use spc_license::{StaticPhpCliLicenseError, ingest_static_php_cli_licenses};
pub use spc_output::{StaticPhpCliOutputReadError, read_static_php_cli_output};
pub use spc_prefix::{
    StaticPhpCliPlatformInputs, StaticPhpCliPrefix, StaticPhpCliPrefixActivation,
    StaticPhpCliPrefixActivationError, StaticPhpCliPrefixBackup, StaticPhpCliPrefixError,
    StaticPhpCliPrefixIdentity, StaticPhpCliProbeExecution, activate_static_php_cli_prefix,
    materialize_static_php_cli_prefix, materialize_static_php_cli_prefix_with_execution,
};
#[cfg(all(unix, feature = "custom-build"))]
pub use spc_source::{StaticPhpCliSource, StaticPhpCliSourceError, static_php_cli_source_commit};
pub use spc_stage::{
    StagedStaticPhpCliPrefix, StaticPhpCliStageError, stage_static_php_cli_prefix,
};
#[cfg(unix)]
pub use tree_identity::{
    PathRefusal, TreeIdentityError, TreeLimit, UnarchivableReason, UnsupportedKind,
};
