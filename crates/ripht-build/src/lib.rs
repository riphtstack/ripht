#![warn(missing_docs)]

//! Reproducible construction of static PHP runtimes.
//!
//! This crate owns construction inputs and provider execution. Product
//! configuration and application bundling remain with the consumer.

mod build_lock;
mod directory_sync;
mod provider;
mod provider_bootstrap;
mod provider_catalog;
mod publication;
mod recipe;
mod spc_license;
mod spc_output;
mod spc_prefix;

pub use build_lock::{
    RESOLVED_BUILD_LOCK_SCHEMA_VERSION, ResolvedArtifact, ResolvedArtifactKind,
    ResolvedArtifactRepresentation, RuntimeBuildLock, RuntimeBuildLockCreateError,
    RuntimeBuildLockError, RuntimeBuildLockJsonError, RuntimeBuildLockProfileError,
    RuntimeBuildLockRecipeError,
};
pub use provider::{
    ProviderCommandPlan, ProviderExecutableError, ProviderOutputError, ProviderPlanError,
    StaticPhpCliBuildPlan, StaticPhpCliOutput, StaticPhpCliProvider,
    static_php_cli_execution_target,
};
pub use provider_bootstrap::{
    ProviderExecutableDisposition, ProviderExecutablePublication,
    StaticPhpCliBootstrapCancellation, StaticPhpCliBootstrapError, StaticPhpCliBootstrapExecution,
    StaticPhpCliBootstrapInputs, StaticPhpCliBootstrapOutput, StaticPhpCliBootstrapTools,
    StaticPhpCliCommandFailure, bootstrap_reviewed_static_php_cli_provider,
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
    activate_static_php_cli_prefix, materialize_static_php_cli_prefix,
};
