#![warn(missing_docs)]

//! Validates static PHP builds, enforces PHP security floors, resolves
//! extension lists, and reads or writes runtime manifests.
//!
//! When Ripht builds a server binary, Cargo links PHP statically into the
//! executable from a local PHP installation prefix. This crate provides the
//! shared validation and metadata layer used by build scripts, `ripht` CLI
//! commands, and hosts — without starting PHP, spawning worker processes, or
//! requiring an async runtime.
//!
//! # What this crate covers
//!
//! - **PHP security floors** ([`PHP_SECURITY_FLOOR`], [`check_php_release`],
//!   [`check_prefix_release`], [`PhpRelease`]): accepts only non-thread-safe
//!   PHP builds on supported branches at or above their security floor
//!   (`8.4.29`, `8.5.14`, `8.6.1`).
//! - **Extension resolution** ([`ExtensionInputs`], [`ExtensionPreset`],
//!   [`PhpExtensionName`], [`BuiltExtension`], [`BuiltExtensions`]): normalizes
//!   and merges extensions requested by presets, Composer `ext-*` entries, and
//!   explicit config into a deterministic sorted list.
//! - **Static PHP prefixes and link plans** ([`select_php_prefix`],
//!   [`validate_runtime_prefix`], [`inspect_link_plan`], [`LINK_PLAN`],
//!   [`LINK_PLAN_SCHEMA_VERSION`]): checks `lib/libphp.a` (or
//!   `lib/php8embed.lib` on Windows), required PHP headers, and schema-6
//!   `lib/ripht-link-plan.json` linker directives.
//! - **Installed build selection** ([`BuildName`], [`BuildId`],
//!   [`BuildSelection`], [`cargo_selection`]): reads and writes `names.toml`
//!   and `selection.toml` so Cargo and the `ripht` CLI agree on which PHP build
//!   is active.
//! - **Runtime profiles and license bundles** ([`RuntimeProfileMetadata`],
//!   [`RuntimeLicenseManifest`], [`RuntimeTargetTriple`]): serializes and
//!   verifies deterministic JSON metadata and license notice directories for a
//!   built PHP runtime.
//!
//! # Example
//!
//! Check a PHP release against the security floor and resolve a project's
//! extension list — no PHP installation required:
//!
//! ```rust
//! use ripht_runtime_manifest::{ExtensionInputs, check_php_release};
//!
//! let release = check_php_release("8.5.14")?;
//! assert_eq!(release.branch(), "8.5");
//!
//! let extensions = ExtensionInputs {
//!     baseline: vec!["curl".into(), "PDO_MYSQL".into()],
//!     composer_required: vec!["ext-mbstring".into(), "ext-pdo_mysql".into()],
//!     explicit_additions: vec!["redis".into()],
//! }
//! .resolve()?;
//!
//! let names: Vec<&str> = extensions.iter().map(|ext| ext.name().as_str()).collect();
//! assert_eq!(names, vec!["curl", "mbstring", "pdo_mysql", "redis"]);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

mod build_contract;
mod build_selection;
pub mod cargo_selection;
mod link_plan_gen;
mod php_config;
mod php_extension;
mod php_release;
mod runtime_license;
mod runtime_profile;

pub use build_contract::{
    LINK_OWNER_ENV, LINK_PLAN, LINK_PLAN_SCHEMA_VERSION, LINUX_REQUIRED_LINK_DIRECTIVES,
    LinkPlanArchive, LinkPlanInput, LinkPlanOutput, LinkPlanPlatformInputs, LinkPlanSchema,
    LinkPlanSourceInputs, LinkPlanTarget, MACOS_REQUIRED_LINK_DIRECTIVES, PHP_8_5_VERSION_ID,
    PHP_8_6_VERSION_ID, PHP_PREFIX_ENV, PHP_VERSION_ENV, PHP_VERSION_HEADER, PHP_VERSION_SELECTORS,
    PhpPrefix, PhpVersionSelectionError, PrefixCandidates, PrefixSelectionError,
    PrefixValidationError, REQUIRED_PHP_HEADERS, StagedLinkPlan, StaticPhpLinkOwner,
    ValidatedLinkPlan, WINDOWS_EMBED_LIBRARY, WINDOWS_REQUIRED_LINK_DIRECTIVES,
    WINDOWS_REQUIRED_PHP_HEADERS, cargo_plan, cargo_plan_from_bytes,
    complete_generated_platform_directives, derive_link_plan, docs_rs_enabled, fallback_prefixes,
    inspect_link_plan, inspect_link_plan_from_bytes, invalid_prefix_message,
    libphp_archives_cli_sapi, link_plan_input, link_plan_schema, missing_prefix_message,
    php_include_dir, php_static_library, php_version_id, prefix_candidates, propagating_directive,
    propagating_directive_for_target, sapi_shim_defines, select_php_prefix,
    selected_prefix_message, staged_link_plan, staged_link_plan_entry, validate_runtime_prefix,
    windows_crt_static_required,
};
pub use build_selection::{
    BuildId, BuildIdError, BuildName, BuildNameError, BuildNames, BuildSelection, NAMES_FILE,
    RECORD_BYTE_LIMIT, SELECTION_FILE, format_build_names, format_build_selection,
    parse_build_names, parse_build_selection, resolve_build_name,
};
pub use link_plan_gen::{
    GenerateError, archive_name, generate as generate_link_plan,
    generate_windows as generate_windows_link_plan,
};
pub use php_config::{PHP_CONFIG, PhpConfigQueryError, query_libs};
pub use php_extension::{
    BuiltExtension, BuiltExtensions, ExtensionArtifact, ExtensionOrigin, PhpExtensionName,
    PhpExtensionNameError,
};
pub use php_release::{
    PHP_MIN_VERSION_ID, PHP_SECURITY_FLOOR, PHP_VERSION_ID_CEILING, PhpRelease, PhpReleaseError,
    PrefixReleaseError, check_php_release, check_prefix_release, php_version, security_floor,
};
pub use runtime_license::{
    LicenseBundleError, LicenseManifestCreateError, LicenseManifestError, LicenseManifestJsonError,
    LicenseManifestProfileError, ProviderPin, RUNTIME_LICENSE_MANIFEST_SCHEMA_VERSION,
    RuntimeLicenseEntry, RuntimeLicenseManifest,
};
pub use runtime_profile::{
    ArtifactReference, ArtifactReferenceError, ExtensionInputs, ExtensionNameError,
    ExtensionPreset, ExtensionResolutionError, ExtensionSource,
    RUNTIME_PROFILE_METADATA_SCHEMA_VERSION, ResolvedExtension, ResolvedExtensions,
    RuntimeArtifactDigests, RuntimeArtifacts, RuntimeProfileError, RuntimeProfileJsonError,
    RuntimeProfileMetadata, RuntimeProvenance, RuntimeSapi, RuntimeTargetTriple,
    RuntimeTargetTripleError, ThreadModel,
};
