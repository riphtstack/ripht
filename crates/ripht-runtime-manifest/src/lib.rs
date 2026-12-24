#![warn(missing_docs)]

//! Provider-neutral PHP runtime identity and static-link manifest validation.
//!
//! This leaf crate defines the immutable runtime profile and the static PHP
//! link-plan contract shared by builders, hosts, and final link owners. It
//! does not initialize PHP, start workers, or depend on an async runtime.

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
