#![warn(missing_docs)]

//! Build custom static PHP runtimes, manage local PHP builds, and pack PHP apps.
//!
//! `ripht-build` handles the three build-time and deployment tasks around a
//! Ripht server:
//!
//! 1. **Build custom static PHP runtimes** — Describe the PHP version, target
//!    platform, SAPIs (`cli` and `embed`), and extensions in a [`RuntimeRecipe`],
//!    pin every resolved source and binary input in a [`RuntimeBuildLock`], and
//!    drive [`static-php-cli`](https://github.com/crazywhalecc/static-php-cli)
//!    to compile a non-thread-safe static PHP prefix. With the `custom-build`
//!    feature enabled, `import_static_php_cli_craft` reads an existing
//!    `craft.yml` file and `StaticPhpCliSourceBuild` builds it from a pinned
//!    `static-php-cli` checkout.
//! 2. **Manage local PHP build generations** — Store immutable PHP runtimes in a
//!    content-addressed [`BuildStore`], register human-readable names with
//!    [`BuildName`], switch defaults or roll back during PHP security updates,
//!    take [`BuildLease`] locks so running workers stay safe, and remove unused
//!    builds with [`BuildStore::gc`].
//! 3. **Pack PHP apps into single-file bundles** — Pack an application directory
//!    (`public/`, source code, and `vendor/` after `composer install --no-dev`)
//!    into a deterministic uncompressed tar archive with
//!    [`ApplicationBundleBuilder`] and [`ApplicationBundle`], then unpack it
//!    once per content hash in a private [`ApplicationCache`]. A bundle holds
//!    only the PHP application files, not the Ripht server executable; ship the
//!    executable beside it.
//!
//! # Example: creating a PHP runtime recipe
//!
//! ```rust
//! use ripht_build::{BuildName, BuildSapi, PackageSourcePolicy, RuntimeRecipe};
//! use ripht_runtime_manifest::{ExtensionInputs, RuntimeTargetTriple};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let target = RuntimeTargetTriple::new("aarch64-apple-darwin")?;
//! let extensions = ExtensionInputs {
//!     baseline: vec!["curl".into(), "mbstring".into(), "pdo_sqlite".into()],
//!     ..ExtensionInputs::new()
//! }
//! .resolve()?;
//!
//! let recipe = RuntimeRecipe::builder("8.5.14", target, extensions)
//!     .sapi(BuildSapi::Cli)
//!     .sapi(BuildSapi::Embed)
//!     .package_source_policy(PackageSourcePolicy::SourceOnly)
//!     .build()?;
//!
//! let name = BuildName::parse(recipe.php_version())?;
//! assert_eq!(name.as_str(), "8.5.14");
//! assert_eq!(recipe.sha256()?.len(), 64);
//! # Ok(())
//! # }
//! ```

mod application_bundle;
mod build_lock;
#[cfg(feature = "custom-build")]
mod craft;
#[cfg_attr(
    not(unix),
    expect(dead_code, reason = "only the store paths reach it off Unix")
)]
mod directory_sync;
#[cfg(unix)]
mod exec_descriptor;
#[cfg(unix)]
mod platform;
#[cfg(unix)]
mod provider;
#[cfg(unix)]
mod provider_bootstrap;
mod provider_catalog;
#[cfg(any(unix, windows))]
mod provider_output;
// Windows has no `current` link, so the code that selects through it is
// unreferenced there.
#[cfg_attr(not(unix), allow(dead_code))]
mod publication;
mod recipe;
#[cfg(unix)]
mod rename_noreplace;
#[cfg(any(unix, windows))]
mod runtime_build;
#[cfg(any(unix, windows))]
mod runtime_probe;
#[cfg(all(unix, feature = "custom-build"))]
mod spc_build;
#[cfg(any(unix, windows))]
mod spc_license;
#[cfg(any(unix, windows))]
mod spc_output;
#[cfg(unix)]
mod spc_prefix;
#[cfg(all(unix, feature = "custom-build"))]
mod spc_source;
#[cfg(unix)]
mod spc_stage;
#[cfg(windows)]
mod spc_windows;
#[cfg(any(unix, windows))]
#[cfg_attr(
    windows,
    allow(
        dead_code,
        unused_imports,
        reason = "Windows uses the digest and the copy, not the archives"
    )
)]
mod tree_identity;
#[cfg(windows)]
mod windows_file;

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
#[cfg(unix)]
pub use platform::{
    CapturedBuildTool, StaticPhpCliPlatformCommandFailure, StaticPhpCliPlatformError,
    StaticPhpCliPlatformExecution, StaticPhpCliPlatformTools,
    collect_static_php_cli_platform_inputs,
};
#[cfg(unix)]
pub use provider::{
    ProviderCommandCancellation, ProviderCommandExecution, ProviderCommandExecutionError,
    ProviderCommandOutcome, ProviderCommandOutput, ProviderCommandPlan, ProviderExecutableError,
    ProviderPlanError, StaticPhpCliBuildPlan, StaticPhpCliProvider, render_static_php_cli_craft,
    static_php_cli_execution_target,
};
#[cfg(unix)]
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
#[cfg(any(unix, windows))]
pub use provider_output::{ProviderOutputError, StaticPhpCliOutput, source_build_lock};
pub use publication::{
    BuildEntry, BuildId, BuildIdError, BuildLease, BuildName, BuildNameError,
    BuildPublicationStore, BuildPublisher, BuildSelection, BuildSelector, BuildSelectorError,
    BuildStage, BuildState, BuildStore, BuildStoreError, BuildStoreListing, BuildVerification,
    CurrentBuild, RuntimeActivationMode, RuntimeGcKeepReason, RuntimeGcKept, RuntimeGcLeftover,
    RuntimeGcLeftoverOutcome, RuntimeGcOptions, RuntimeGcReport, RuntimePublicationDisposition,
    RuntimePublicationError, RuntimePublicationInputsError, RuntimePublicationOutcome,
    RuntimePublicationStoreError, RuntimeSelectDisposition, RuntimeSelectOutcome,
    RuntimeVerification, validate_runtime_publication_inputs,
};
pub use recipe::{
    BuildSapi, PackageSourcePolicy, PhpConfigurationLayout, RUNTIME_RECIPE_SCHEMA_VERSION,
    RuntimeRecipe, RuntimeRecipeBuilder, RuntimeRecipeError, RuntimeRecipeJsonError,
    SourceOverride,
};
#[cfg(unix)]
pub use runtime_build::{BuildAssembly, RuntimeBuildError};
#[cfg(any(unix, windows))]
pub use runtime_build::{BuildTree, RuntimeAssemblyError};
#[cfg(windows)]
pub use runtime_probe::RuntimeProbeError;
#[cfg(all(unix, feature = "custom-build"))]
pub use spc_build::{StaticPhpCliSourceBuild, StaticPhpCliSourceBuildError};
#[cfg(any(unix, windows))]
pub use spc_license::{StaticPhpCliLicenseError, ingest_static_php_cli_licenses};
#[cfg(any(unix, windows))]
pub use spc_output::{StaticPhpCliOutputReadError, read_static_php_cli_output};
#[cfg(unix)]
pub use spc_prefix::{
    StaticPhpCliPlatformInputs, StaticPhpCliPrefix, StaticPhpCliPrefixActivation,
    StaticPhpCliPrefixActivationError, StaticPhpCliPrefixBackup, StaticPhpCliPrefixError,
    StaticPhpCliPrefixIdentity, StaticPhpCliProbeExecution, activate_static_php_cli_prefix,
    materialize_static_php_cli_prefix, materialize_static_php_cli_prefix_with_execution,
};
#[cfg(all(unix, feature = "custom-build"))]
pub use spc_source::{StaticPhpCliSource, StaticPhpCliSourceError, static_php_cli_source_commit};
#[cfg(unix)]
pub use spc_stage::{
    StagedStaticPhpCliPrefix, StaticPhpCliStageError, stage_static_php_cli_prefix,
};
#[cfg(windows)]
pub use spc_windows::{
    StaticPhpCliWindowsProvenanceError, record_static_php_cli_windows_provenance,
};
#[cfg(any(unix, windows))]
pub use tree_identity::{
    PathRefusal, TreeIdentityError, TreeLimit, UnarchivableReason, UnsupportedKind,
};
