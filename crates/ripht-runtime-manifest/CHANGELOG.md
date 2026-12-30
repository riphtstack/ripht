# Changelog

## [0.4.0-beta.15] - 2026-12-30

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.14] - 2026-12-29

### Breaking changes

- `RuntimeProfile::new` takes a `RuntimeProfileInput`.
- `LinkPlanGenerateError::NoLibs` and `LinkPlanGenerateError::UnknownToken` name
  the `php-config` command in `command`.
- `ExtensionNameError::Prefixed` and `ExtensionNameError::InvalidCharacter` hold
  the refused `name`.
- `PrefixCandidates::Fallbacks` holds `version` and `prefixes`.
- `cargo_selection::STORE_ENV` is `"RIPHT_BUILD_STORE"`, and the `ripht.toml`
  key is `[build] store`.

#### Renamed or replaced

| Old | New |
| --- | --- |
| `RuntimeProfileMetadata` | `RuntimeProfile` |
| `RuntimeProfileMetadata::validate` | `RuntimeProfile::ensure_valid` |
| `RUNTIME_PROFILE_METADATA_SCHEMA_VERSION` | `RUNTIME_PROFILE_SCHEMA_VERSION` |
| `RuntimeTargetTriple::triple` | `RuntimeTargetTriple::as_str`, also through `Display` and `AsRef<str>` |
| `RuntimeLicenseManifest::validate` | `RuntimeLicenseManifest::ensure_valid` |
| `RuntimeLicenseManifest::validate_runtime_profile` | `RuntimeLicenseManifest::ensure_runtime_profile` |
| `RuntimeLicenseManifest::validate_bundle` | `RuntimeLicenseManifest::ensure_notices` |
| `LicenseBundleError` | `LicenseNoticesError` |
| `check_php_release` | `ensure_php_release` |
| `check_prefix_release` | `ensure_prefix_release` |
| `windows_crt_static_required` | `ensure_windows_crt_static` |
| `libphp_archives_cli_sapi` | `libphp_contains_cli_sapi` |
| `docs_rs_enabled` | `is_docs_rs` |
| `validate_runtime_prefix` | `ensure_php_prefix` |
| `GenerateError` | `LinkPlanGenerateError` |
| `propagating_directive` | `propagating_directive_for_target`, which takes the target's operating system |
| `ExtensionPreset`, `ExtensionInputs::from_preset` | the list `ExtensionInputs::baseline` |

#### Removed

- `ProviderPin::execution_target`. The JSON of a license manifest or a build
  lock holds the field.
- `cargo_plan`, `staged_link_plan`, `missing_prefix_message`,
  `invalid_prefix_message`, `selected_prefix_message`, `PHP_MIN_VERSION_ID`,
  `PHP_VERSION_ID_CEILING`, `LinkPlanArchive`, `LinkPlanPlatformInputs` and
  `LinkPlanTarget`.
- `RuntimeLicenseManifest::runtime_profile_sha256`,
  `ValidatedLinkPlan::{target, archives, platform_inputs,
  resolved_php_version}`, `LinkPlanSourceInputs::{php_tarball,
  php_tarball_hash}`, and `len`, `is_empty` and `as_slice` on `BuiltExtensions`
  and `ResolvedExtensions`.

### Added

- `is_sha256` and `directives_sha256`.
- `CargoPrefixOrigin::Environment`.
- `LinkPlanGenerateError`, `PrefixValidationError` and `PrefixSelectionError`
  implement `std::error::Error`.

### Fixed

- A prefix whose PHP config header cannot be read is refused with
  `PrefixReleaseError::ConfigHeaderUnreadable { header, reason }`
  (`RIPHT_PHP_CONFIG_HEADER_UNREADABLE`), since that header tells whether PHP is
  thread-safe.

## [0.4.0-beta.13] - 2026-12-28

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.12] - 2026-12-27

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.11] - 2026-12-27

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.10] - 2026-12-26

### Changed
- When the PHP build Cargo would link is below its security floor, the error
  says to update Ripht before running `ripht use`.

## [0.4.0-beta.9] - 2026-12-26

### Added
- The runtime profile reads an `x86_64-pc-windows-msvc` target as OS `windows`
  and environment `msvc`.

## [0.4.0-beta.8] - 2026-12-26

### Added

- `format_build_names` and `format_build_selection` write `names.toml` and
  `selection.toml` in the form `parse_build_names` and `parse_build_selection`
  read.

### Changed

- On Windows, Cargo's PHP selection errors suggest `ripht use` before
  `RIPHT_PHP_SAPI_PREFIX`.

## [0.4.0-beta.6] - 2026-12-21

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.5] - 2026-12-20

### Changed

- A Windows prefix must ship `sapi/cli/cli.h` (`WINDOWS_REQUIRED_PHP_HEADERS`);
  one without it is refused before Cargo compiles the C shim that includes it.

## [0.4.0-beta.4] - 2026-12-18

### Added
- `LINK_PLAN_SCHEMA_VERSION` (6), `LinkPlanSchema` and `link_plan_schema`, which
  reads a link plan's `schema_version` before its fields.
- `PrefixValidationError::UnsupportedLinkPlanSchema { path, found }`: a staged
  plan of another schema is refused with `RIPHT_LINK_PLAN_OUTDATED` (rebuild or
  download the prefix with this Ripht) or `RIPHT_LINK_PLAN_NEWER`.
- `PrefixValidationError::MissingWindowsConfigHeader`: a Windows prefix with
  neither `main/php_config.h` nor `main/config.w32.h`.

### Changed
- `PHP_SECURITY_FLOOR` is 8.4.29, 8.5.14 and 8.6.1, so a prefix, recipe or
  artifact holding an older release of its branch is refused.
- **Breaking:** link plans are schema 6. `source_inputs` has no
  `swoole_coroutine_context`, and a schema-5 plan is refused.
- A prefix no longer needs compiled JIT or a `swoole_stdext.o` member to be
  selected, and a Windows prefix is no longer checked for `SW_STDEXT` or
  `HAVE_JIT`.

### Removed
- **Breaking:** `validate_static_runtime_contract`,
  `PrefixValidationError::StaticRuntimeContract` and
  `LinkPlanSourceInputs::swoole_coroutine_context`.

## [0.4.0-beta.3] - 2026-12-13

### Added
- First release: PHP runtime identity, the static-link plan contract, and the PHP security floor.
- `PHP_CONFIG` names a prefix's `bin/php-config`. `query_libs` runs
  `php-config --libs` under a deadline and a capture limit and returns its
  output as a `String`; output that is not UTF-8 is
  `PhpConfigQueryError::NotUtf8`.
- `derive_link_plan` derives a macOS link plan from a prefix's
  `php-config --libs` and validates it against the contract.
- `PrefixValidationError::PhpConfigUnavailable` (`RIPHT_PHP_CONFIG_UNAVAILABLE`)
  is a `php-config` that cannot be started, read or waited on, or that does not
  finish within its deadline. Output over the capture limit, an unsuccessful
  exit, non-UTF-8 output and empty output are `RIPHT_PHP_CONFIG_INVALID`.
- `PrefixSelectionError::FallbackUnverified { prefix, cause }` stops fallback
  selection at a prefix whose `php-config` is unavailable, so no later fallback
  is selected in its place. `PrefixSelectionError::NoUsableFallback { rejected }`
  lists every refused fallback, in lookup order, with its cause.
