# Changelog

## [Unreleased]

### Added

- `BuildStoreListing::unrecognized` reports entries inside a build store that
  Ripht did not create.
- `CleanLeftoverOutcome::NotRemoved { reason }` (code `"not_removed"`,
  `CleanLeftoverOutcome::reason()`) reports PHP links `clean` could not remove
  while continuing cleanup.
- `BuildPublicationStoreError::UnsupportedPlatform` (code
  `"store_unsupported"`).
- `CraftImportError::UnsupportedExtension { name }`.
- `static_php_cli::LicenseError::FileTooLarge { path, limit }`.
- `static_php_cli::SourceError::{Git, Commit, Digest}` structured variants.

### Changed

- **Breaking:** `RESOLVED_BUILD_LOCK_SCHEMA_VERSION` ->
  `RUNTIME_BUILD_LOCK_SCHEMA_VERSION`.
- **Breaking:** `RuntimeBuildLock::new` and `new_with_resolved_extensions` ->
  unified `RuntimeBuildLock::new(recipe, provider, built_extensions,
  artifacts)`; `RuntimeBuildLock::resolved_extensions` -> `built_extensions`
  (saved JSON key `"resolved_extensions"` unchanged);
  `RuntimeBuildLock::{validate, validate_recipe, validate_runtime_profile}` ->
  `{ensure_valid, ensure_recipe, ensure_runtime_profile}`.
- **Breaking:** `RuntimeRecipe::validate` -> `ensure_valid`;
  `ApplicationCache::verify` -> `ensure_valid`.
- **Breaking:** `BuildStore::gc(RuntimeGcOptions { dry_run })` ->
  `BuildStore::clean(BuildCleanMode::{Apply, DryRun})`; `RuntimeGcReport` ->
  `BuildCleanReport` (`dry_run: bool` -> `mode: BuildCleanMode`, `retired` ->
  `removed`); `RuntimeGcKeepReason` -> `BuildKeepReason`; `RuntimeGcKept` ->
  `KeptBuild`; `RuntimeGcLeftover` -> `CleanLeftover`;
  `RuntimeGcLeftoverOutcome` -> `CleanLeftoverOutcome`.
- **Breaking:** `BuildStore::install(source, Option<mode>)` ->
  `BuildStore::install(source)` plus `#[cfg(unix)]
  BuildStore::install_and_activate(source, mode)`.
- **Breaking:** `BuildStore::{acquire_lease, acquire_named, acquire_build,
  acquire_default, lease_worker, generation_path}` -> `{lease_current,
  lease_named, lease_build, lease_default, lease_build_worker, build_path}`.
- **Breaking:** `RuntimeActivationMode` -> `BuildActivationMode`;
  `RuntimePublicationOutcome` -> `BuildPublicationOutcome`;
  `RuntimePublicationDisposition` -> `BuildPublicationDisposition`;
  `RuntimePublicationInputsError` -> `BuildPublicationInputsError`;
  `RuntimePublicationStoreError` -> `BuildPublicationStoreError`;
  `RuntimeVerification` -> `BuildVerificationMode`; `RuntimeSelectDisposition`
  -> `BuildSelectDisposition`; `RuntimeSelectOutcome` -> `BuildSelectOutcome`;
  `RuntimeAssemblyError` -> `BuildTreeError`;
  `validate_runtime_publication_inputs` -> `ensure_build_publication_inputs`.
- **Breaking:** Error codes: `runtime_not_found` -> `build_not_found`;
  `runtime_identity_mismatch` -> `build_identity_mismatch`; `runtime_invalid` ->
  `build_invalid`; `runtime_not_ready` -> `build_not_ready`;
  `runtime_tree_invalid` -> `build_tree_invalid`; `runtime_build_failed` ->
  `build_failed`.
- **Breaking:** The `static-php-cli` APIs are in `pub mod static_php_cli`,
  without the repeated `StaticPhpCli` prefix: `SourceBuild`,
  `SourceBuildError` (`Cancelled` -> `Canceled`), `Source`, `SourceError`,
  `source_commit`, `Output`, `OutputError`, `OutputReadError`, `read_output`,
  `source_build_lock`, `LicenseError` (`Bundle` -> `Notices`),
  `ingest_licenses`, `Prefix`, `PrefixError`, `PrefixIdentity`,
  `PlatformInputs`, `materialize_prefix`, `StagedPrefix`, `StageError`,
  `stage_prefix`, `PlatformTools`, `PlatformExecution`, `PlatformError`,
  `PlatformCommandFailure`, `collect_platform_inputs`, `execution_target`,
  `HostTargetError`, `import_craft`, `ImportedCraft`, `CraftImportError`,
  `render_craft`, `CraftRenderError`, `WindowsProvenanceError`,
  `record_windows_provenance`.
- **Breaking:** Error type renames in `static_php_cli`: `ProviderPlanError` ->
  `CraftRenderError`, `ProviderExecutableError` -> `HostTargetError`, and
  `ProviderOutputError` -> `OutputError`.
- Error messages say `static-php-cli`, `PHP build`, `build selector` and
  `build store`.
- **Breaking:** `CleanLeftoverOutcome` is not `Copy`, and
  `CleanLeftoverOutcome::code(&self)` borrows `self`.
- **Breaking:** `static_php_cli::SourceError::next_command` takes
  `(repository, build_arguments)`.
- **Breaking:** `ExtensionNameError` (`Prefixed`, `InvalidCharacter`) carries
  the offending `name`.
- Concurrent installs of the same build serialize and reuse the winning install;
  lookups take no store lock and never wait for an install.
- License ingestion accepts multiple license notice files per library.
- Staging and store installs sync each file once and hash the macOS SDK once.

### Fixed

- Store listing, activation and cleanup work with unrecognized files such as
  `.DS_Store` in the store.
- An interrupted transaction that wrote no intent record is discarded instead of
  blocking later commands.
- Reinstalling a build whose directory became writable validates and restores
  read-only permissions.
- `BuildStore::clean` removes a build's `php/` link alongside the build, and
  fails upfront if `php/` is unusable.
- Looking up a build succeeds concurrently while another process activates it.
- A damaged build already in the store reports `store_failed` naming its
  directory instead of blaming the incoming build.
- Staging accepts a directory whose timestamps are reset meanwhile, such as by a
  backup tool.
- Unreadable `static-php-cli` checkouts surface Git's error message.
- Unsupported extensions are rejected by name and `ext-zend-opcache` is
  accepted.
- On Windows, unreadable files fail immediately without retrying and failed
  metadata writes clean up partial files.

### Removed

- **Breaking:** Downloading static-php-cli:
  `acquire_reviewed_static_php_cli_provider`,
  `bootstrap_reviewed_static_php_cli_provider`,
  `reuse_reviewed_static_php_cli_provider`, `reviewed_static_php_cli_provider`,
  `ReviewedStaticPhpCliProvider`, `ReviewedProviderAcquisitionTools`,
  `ReviewedProviderCache`, `ReviewedProviderError`,
  `ProviderExecutableDisposition`, `ProviderExecutablePublication`,
  `StaticPhpCliBootstrapCancellation`, `StaticPhpCliBootstrapError`,
  `StaticPhpCliBootstrapExecution`, `StaticPhpCliBootstrapInputs`,
  `StaticPhpCliBootstrapOutput`, `StaticPhpCliBootstrapTools` and
  `StaticPhpCliCommandFailure`. `static_php_cli::SourceBuild`, with the
  `custom-build` feature, builds PHP from a static-php-cli checkout.
- **Breaking:** Running a static-php-cli executable: `StaticPhpCliProvider`,
  `StaticPhpCliBuildPlan`, `ProviderCommandPlan`, `ProviderCommandCancellation`,
  `ProviderCommandExecution`, `ProviderCommandExecutionError`,
  `ProviderCommandOutcome`, `ProviderCommandOutput`, `CapturedBuildTool` and
  `resolve_macos_developer_tool`. Use `static_php_cli::SourceBuild`.
- **Breaking:** Assembling a build from static-php-cli's output:
  `BuildAssembly`, `BuildStore::build` and `RuntimeBuildError`. Use
  `BuildTree::from_prefix_artifact`, then `BuildStore::install`.
- **Breaking:** Publishing into a store without `BuildStore`:
  `BuildPublicationStore`, `BuildPublisher`, `BuildStage` and
  `RuntimePublicationError`. Use `BuildStore::install`.
- **Breaking:** Activating a prefix: `activate_static_php_cli_prefix`,
  `StaticPhpCliPrefixActivation`, `StaticPhpCliPrefixActivationError` and
  `StaticPhpCliPrefixBackup`. `BuildStore::select` sets the default build.
- **Breaking:** Custom limits for running a prefix's PHP:
  `StaticPhpCliProbeExecution`, `StaticPhpCliPrefix::open_with_execution` and
  `materialize_static_php_cli_prefix_with_execution`. Use
  `static_php_cli::Prefix::open` and `static_php_cli::materialize_prefix`, which
  allow 15 seconds and 1 MiB of output.
- **Breaking:** `ResolvedArtifact::representation`,
  `ResolvedArtifact::replay_sha256` and `ResolvedArtifactRepresentation`. A
  build lock's JSON holds both fields.
- **Breaking:** Error variants:
  - `BuildStoreError::Selector`. `BuildSelector::parse` returns
    `BuildSelectorError`.
  - `StaticPhpCliPrefixError::{InvalidActivationIdentity,
    InvalidProbeExecution}`. A prefix tree that can't be verified is
    `UnverifiedTree`.
  - `RuntimeAssemblyError::{BuildLock, ProviderOutput, Recipe}`.
  - `ProviderOutputError::{Plan, ReplayMismatch}`.
  - Every `ProviderExecutableError` but `UnsupportedHost`.
  - `ProviderPlanError::{BuildLockProviderMismatch, CraftManifestIo, Executable,
    InvalidProviderName, MissingReplayArtifact, RecipeTargetMismatch,
    ReplayArtifactDigestMismatch, ReplayArtifactRead,
    ReplayDirectoryDigestMismatch, ReplayRecipe, SourceOverridesRequireStaging,
    UnexpectedReplayArtifact, UnsupportedBuildTarget, WorkingDirectory}`.
- **Breaking:** Error codes: `provider_output_invalid` from
  `RuntimeAssemblyError`, and `selector_invalid` from `BuildStoreError`.
- **Breaking:** `ApplicationCache::remove_orphaned_stages`,
  `ApplicationManifest::php_extensions`, `BuildStore::show`,
  `BuildState::is_ready`, `BuildSelector::MINIMUM_LENGTH`,
  `BuildSelector::as_str`, `RuntimeRecipeBuilder::source_override`,
  `static_php_cli::Prefix::{php_sha256, directives_sha256, loaded_extensions}`,
  `static_php_cli::PlatformExecution::{timeout, shutdown_grace,
  output_limit_bytes}`, `static_php_cli::PrefixIdentity::{schema_version,
  recipe_sha256, build_lock_sha256, tree_sha256, php_sha256, link_plan_sha256,
  directives_sha256, patched_files_sha256}`, and
  `static_php_cli::LicenseError::{MultipleNoticesUnsupported, SummaryTooLarge,
  NoticeTooLarge}`.

## [0.4.0-beta.13] - 2026-12-28

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.12] - 2026-12-27

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.11] - 2026-12-27

### Added
- `ApplicationBundleBuilder::exclude` leaves a path, and everything under it,
  out of an application bundle.
- `ApplicationCache::open_published` opens a cache that already holds a bundle,
  without writing to it.

### Changed
- Packing and extracting an application bundle opens each directory once. On
  macOS, extracting a tree of 6,800 files takes about a third of the time.

## [0.4.0-beta.10] - 2026-12-26

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.9] - 2026-12-26

### Added
- On Windows, `BuildStore` publishes, names, leases and collects PHP builds, and
  `select_named` sets the default; `select` and an activating `install` return
  `UnsupportedPlatform`. A lease is a share-mode handle on the build's
  directory: collection keeps a build in use, and removing its name returns
  `BuildStoreError::LeaseContended` ("the PHP build is in use"). Leasing,
  removing or collecting a build on a network drive is refused.
- On Windows, `BuildTree::from_prefix_artifact` builds a runtime generation from
  a static Windows PHP prefix: `prefix\`, `worker.exe` (a copy of the Ripht
  executable, which also runs PHP), `notices\` and its manifests.
- `ripht-prefix stage-windows` records a Windows PHP prefix's recipe, build lock
  and link plan from its static-php-cli workspace.
- A build lock leaves out static-php-cli's build tools (`type: tool`, such as
  Meson and Ninja on Windows): a tool isn't part of the prefix and carries no
  license notice.

## [0.4.0-beta.8] - 2026-12-26

### Changed

- A staged prefix whose build produced `lib/libsqlite3.a` also holds the
  matching `include/sqlite3.h` and `include/sqlite3ext.h`, so code that links
  the prefix's SQLite compiles against the same version.

## [0.4.0-beta.6] - 2026-12-21

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.5] - 2026-12-20

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.4] - 2026-12-18

### Added
- `BuildStore::replace_name` moves a name from one ready generation to another,
  and moves the default with it when the default was that name and generation.
- `BuildStore::generation_path` returns the directory of a generation.

### Changed
- **Breaking:** staged prefixes carry a schema-6 link plan with no coroutine
  context.

### Fixed
- The staged PHP worker check uses the PHP linked into the worker binary.
- `BuildStore::replace_name` can be retried if writing the replacement name
  fails after the default moves.

### Removed
- **Breaking:** `StaticPhpCliPrefixError::InvalidRuntimeContract`. A recipe's
  extensions no longer change what its prefix must contain.

## [0.4.0-beta.3] - 2026-12-13

### Added
- First release: reproducible static PHP runtime construction and the `ripht-prefix` tool.
- `code()` returns the stable snake_case code `ripht` emits:
  `RuntimePublicationStoreError`, `RuntimeStoreError`, `RuntimeAssemblyError`
  and `RuntimeBuildError` as `error.code`; `RuntimeGenerationState` as a
  generation's `state`, with `is_ready()` and `reason()`; `RuntimeGcKeepReason`
  as a kept generation's `reason`, with `reason()` for an unsafe entry's detail;
  `RuntimeGcLeftoverOutcome` and `RuntimePublicationDisposition` as `outcome`
  and `disposition`.
- `RuntimeGenerationState`, `StaticPhpCliCommandFailure`,
  `StaticPhpCliPlatformCommandFailure`, `ProviderCommandOutcome`,
  `UnsupportedKind`, `UnarchivableReason`, `PathRefusal` and `TreeLimit` are
  `#[non_exhaustive]`.
