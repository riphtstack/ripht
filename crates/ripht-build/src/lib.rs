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
//!    feature enabled, [`static_php_cli::import_craft`] reads an existing
//!    `craft.yml` file and [`static_php_cli::SourceBuild`] builds it from a pinned
//!    `static-php-cli` checkout.
//! 2. **Manage installed PHP builds** — Store immutable PHP builds in a
//!    content-addressed [`BuildStore`], register human-readable names with
//!    [`BuildName`], switch defaults or roll back during PHP security updates,
//!    take [`BuildLease`] locks so running workers stay safe, and remove unused
//!    builds with [`BuildStore::clean`].
//! 3. **Pack PHP apps into app bundles** — Pack an application directory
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
#[cfg(any(unix, feature = "custom-build"))]
mod craft;
#[cfg_attr(
    not(unix),
    expect(dead_code, reason = "only the store paths reach it off Unix")
)]
mod directory_sync;
#[cfg(unix)]
mod exec_descriptor;
mod file_snapshot;
#[cfg(unix)]
mod platform;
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
    RUNTIME_BUILD_LOCK_SCHEMA_VERSION, ResolvedArtifact, ResolvedArtifactKind, RuntimeBuildLock,
    RuntimeBuildLockCreateError, RuntimeBuildLockError, RuntimeBuildLockJsonError,
    RuntimeBuildLockProfileError, RuntimeBuildLockRecipeError,
};
pub use publication::{
    BuildActivationMode, BuildCleanMode, BuildCleanReport, BuildEntry, BuildId, BuildIdError,
    BuildKeepReason, BuildLease, BuildName, BuildNameError, BuildPublicationDisposition,
    BuildPublicationInputsError, BuildPublicationOutcome, BuildPublicationStoreError,
    BuildSelectDisposition, BuildSelectOutcome, BuildSelection, BuildSelector, BuildSelectorError,
    BuildState, BuildStore, BuildStoreError, BuildStoreListing, BuildVerification,
    BuildVerificationMode, CleanLeftover, CleanLeftoverOutcome, CurrentBuild, KeptBuild,
    ensure_build_publication_inputs,
};
pub use recipe::{
    BuildSapi, PackageSourcePolicy, PhpConfigurationLayout, RUNTIME_RECIPE_SCHEMA_VERSION,
    RuntimeRecipe, RuntimeRecipeBuilder, RuntimeRecipeError, RuntimeRecipeJsonError,
    SourceOverride,
};
#[cfg(any(unix, windows))]
pub use runtime_build::{BuildTree, BuildTreeError};
#[cfg(windows)]
pub use runtime_probe::RuntimeProbeError;
#[cfg(any(unix, windows))]
pub use tree_identity::{
    PathRefusal, TreeIdentityError, TreeLimit, UnarchivableReason, UnsupportedKind,
};

/// `static-php-cli` source builds, craft manifests, prefix staging, and license ingestion.
pub mod static_php_cli {
    #[cfg(feature = "custom-build")]
    pub use crate::craft::{CraftImportError, ImportedCraft, import_craft};
    #[cfg(unix)]
    pub use crate::craft::{CraftRenderError, render_craft};
    #[cfg(unix)]
    pub use crate::platform::{
        HostTargetError, StaticPhpCliPlatformCommandFailure as PlatformCommandFailure,
        StaticPhpCliPlatformError as PlatformError,
        StaticPhpCliPlatformExecution as PlatformExecution,
        StaticPhpCliPlatformTools as PlatformTools,
        collect_static_php_cli_platform_inputs as collect_platform_inputs, execution_target,
    };
    #[cfg(any(unix, windows))]
    pub use crate::provider_output::{
        ProviderOutputError as OutputError, StaticPhpCliOutput as Output, source_build_lock,
    };
    #[cfg(all(unix, feature = "custom-build"))]
    pub use crate::spc_build::{
        StaticPhpCliSourceBuild as SourceBuild, StaticPhpCliSourceBuildError as SourceBuildError,
    };
    #[cfg(any(unix, windows))]
    pub use crate::spc_license::{
        StaticPhpCliLicenseError as LicenseError, ingest_static_php_cli_licenses as ingest_licenses,
    };
    #[cfg(any(unix, windows))]
    pub use crate::spc_output::{
        StaticPhpCliOutputReadError as OutputReadError, read_static_php_cli_output as read_output,
    };
    #[cfg(unix)]
    pub use crate::spc_prefix::{
        StaticPhpCliPlatformInputs as PlatformInputs, StaticPhpCliPrefix as Prefix,
        StaticPhpCliPrefixError as PrefixError, StaticPhpCliPrefixIdentity as PrefixIdentity,
        materialize_static_php_cli_prefix as materialize_prefix,
    };
    #[cfg(all(unix, feature = "custom-build"))]
    pub use crate::spc_source::{
        StaticPhpCliSource as Source, StaticPhpCliSourceError as SourceError,
        static_php_cli_source_commit as source_commit,
    };
    #[cfg(unix)]
    pub use crate::spc_stage::{
        StagedStaticPhpCliPrefix as StagedPrefix, StaticPhpCliStageError as StageError,
        stage_static_php_cli_prefix as stage_prefix,
    };
    #[cfg(windows)]
    pub use crate::spc_windows::{
        StaticPhpCliWindowsProvenanceError as WindowsProvenanceError,
        record_static_php_cli_windows_provenance as record_windows_provenance,
    };
}

/// Formats a build failure and its causes as one line for a command or build log.
pub fn build_diagnostic(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut cause = error.source();
    while let Some(reason) = cause {
        message.push_str(": ");
        message.push_str(&reason.to_string());
        cause = reason.source();
    }
    message.lines().map(str::trim).collect::<Vec<_>>().join(" ")
}
