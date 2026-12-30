# Changelog

## [0.4.0-beta.15] - 2026-12-30

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.14] - 2026-12-29

### Breaking changes

- `RuntimeBuildLock::new` takes `(recipe, provider, built_extensions,
  artifacts)`. The key `"resolved_extensions"` in a saved build lock stays.
- `BuildStore::install` takes only the source.
  `BuildStore::install_and_activate(source, mode)`, on macOS and Linux, also
  activates the build.
- `BuildStore::clean` takes a `BuildCleanMode`, `Apply` or `DryRun`.
- `CleanLeftoverOutcome` is not `Copy`, and `CleanLeftoverOutcome::code` borrows
  `self`.
- `static_php_cli::SourceError::next_command` takes `(repository,
  build_arguments)`.
- Error codes begin with `build_` instead of `runtime_`, such as
  `build_not_found` for `runtime_not_found`, and `runtime_build_failed` is
  `build_failed`. `provider_output_invalid` and `selector_invalid` are gone.

#### Renamed or replaced

The `static-php-cli` items are in the module `static_php_cli`, without
`StaticPhpCli` or `static_php_cli` in their own names.

| Old | New |
| --- | --- |
| `RESOLVED_BUILD_LOCK_SCHEMA_VERSION` | `RUNTIME_BUILD_LOCK_SCHEMA_VERSION` |
| `RuntimeBuildLock::new_with_resolved_extensions` | `RuntimeBuildLock::new` |
| `RuntimeBuildLock::resolved_extensions` | `RuntimeBuildLock::built_extensions` |
| `RuntimeBuildLock::validate` | `RuntimeBuildLock::ensure_valid` |
| `RuntimeBuildLock::validate_recipe` | `RuntimeBuildLock::ensure_recipe` |
| `RuntimeBuildLock::validate_runtime_profile` | `RuntimeBuildLock::ensure_runtime_profile` |
| `RuntimeRecipe::validate` | `RuntimeRecipe::ensure_valid` |
| `ApplicationCache::verify` | `ApplicationCache::ensure_valid` |
| `BuildStore::gc` | `BuildStore::clean` |
| `BuildStore::acquire_lease` | `BuildStore::lease_current` |
| `BuildStore::acquire_named` | `BuildStore::lease_named` |
| `BuildStore::acquire_build` | `BuildStore::lease_build` |
| `BuildStore::acquire_default` | `BuildStore::lease_default` |
| `BuildStore::lease_worker` | `BuildStore::lease_build_worker` |
| `BuildStore::generation_path` | `BuildStore::build_path` |
| `RuntimeGcOptions` | `BuildCleanMode` |
| `RuntimeGcReport` | `BuildCleanReport` |
| `RuntimeGcReport::dry_run` | `BuildCleanReport::mode` |
| `RuntimeGcReport::retired` | `BuildCleanReport::removed` |
| `RuntimeGcKeepReason` | `BuildKeepReason` |
| `RuntimeGcKept` | `KeptBuild` |
| `RuntimeGcLeftover` | `CleanLeftover` |
| `RuntimeGcLeftoverOutcome` | `CleanLeftoverOutcome` |
| `RuntimeActivationMode` | `BuildActivationMode` |
| `RuntimePublicationOutcome` | `BuildPublicationOutcome` |
| `RuntimePublicationDisposition` | `BuildPublicationDisposition` |
| `RuntimePublicationInputsError` | `BuildPublicationInputsError` |
| `RuntimePublicationStoreError` | `BuildPublicationStoreError` |
| `RuntimeVerification` | `BuildVerificationMode` |
| `RuntimeSelectDisposition` | `BuildSelectDisposition` |
| `RuntimeSelectOutcome` | `BuildSelectOutcome` |
| `RuntimeAssemblyError` | `BuildTreeError` |
| `validate_runtime_publication_inputs` | `ensure_build_publication_inputs` |
| `ProviderPlanError` | `static_php_cli::CraftRenderError` |
| `ProviderExecutableError` | `static_php_cli::HostTargetError` |
| `ProviderOutputError` | `static_php_cli::OutputError` |
| `CraftImportError` | `static_php_cli::CraftImportError` |
| `ImportedCraft` | `static_php_cli::ImportedCraft` |
| `source_build_lock` | `static_php_cli::source_build_lock` |
| `StagedStaticPhpCliPrefix` | `static_php_cli::StagedPrefix` |
| `StaticPhpCliLicenseError` | `static_php_cli::LicenseError` |
| `StaticPhpCliLicenseError::Bundle` | `static_php_cli::LicenseError::Notices` |
| `StaticPhpCliOutput` | `static_php_cli::Output` |
| `StaticPhpCliOutput::resolved_extensions` | `static_php_cli::Output::built_extensions` |
| `StaticPhpCliOutputReadError` | `static_php_cli::OutputReadError` |
| `StaticPhpCliPlatformCommandFailure` | `static_php_cli::PlatformCommandFailure` |
| `StaticPhpCliPlatformError` | `static_php_cli::PlatformError` |
| `StaticPhpCliPlatformExecution` | `static_php_cli::PlatformExecution` |
| `StaticPhpCliPlatformInputs` | `static_php_cli::PlatformInputs` |
| `StaticPhpCliPlatformTools` | `static_php_cli::PlatformTools` |
| `StaticPhpCliPrefix` | `static_php_cli::Prefix` |
| `StaticPhpCliPrefixError` | `static_php_cli::PrefixError` |
| `StaticPhpCliPrefixIdentity` | `static_php_cli::PrefixIdentity` |
| `StaticPhpCliSource` | `static_php_cli::Source` |
| `StaticPhpCliSourceBuild` | `static_php_cli::SourceBuild` |
| `StaticPhpCliSourceBuildError` | `static_php_cli::SourceBuildError` |
| `StaticPhpCliSourceBuildError::Cancelled` | `static_php_cli::SourceBuildError::Canceled` |
| `StaticPhpCliSourceError` | `static_php_cli::SourceError` |
| `StaticPhpCliStageError` | `static_php_cli::StageError` |
| `StaticPhpCliWindowsProvenanceError` | `static_php_cli::WindowsProvenanceError` |
| `collect_static_php_cli_platform_inputs` | `static_php_cli::collect_platform_inputs` |
| `import_static_php_cli_craft` | `static_php_cli::import_craft` |
| `ingest_static_php_cli_licenses` | `static_php_cli::ingest_licenses` |
| `materialize_static_php_cli_prefix` | `static_php_cli::materialize_prefix` |
| `read_static_php_cli_output` | `static_php_cli::read_output` |
| `record_static_php_cli_windows_provenance` | `static_php_cli::record_windows_provenance` |
| `render_static_php_cli_craft` | `static_php_cli::render_craft` |
| `stage_static_php_cli_prefix` | `static_php_cli::stage_prefix` |
| `static_php_cli_execution_target` | `static_php_cli::execution_target` |
| `static_php_cli_source_commit` | `static_php_cli::source_commit` |

#### Removed

- Downloading static-php-cli: `acquire_reviewed_static_php_cli_provider`,
  `bootstrap_reviewed_static_php_cli_provider`,
  `reuse_reviewed_static_php_cli_provider`, `reviewed_static_php_cli_provider`,
  `ReviewedStaticPhpCliProvider`, `ReviewedProviderAcquisitionTools`,
  `ReviewedProviderCache`, `ReviewedProviderError`,
  `ProviderExecutableDisposition`, `ProviderExecutablePublication`,
  `StaticPhpCliBootstrapCancellation`, `StaticPhpCliBootstrapError`,
  `StaticPhpCliBootstrapExecution`, `StaticPhpCliBootstrapInputs`,
  `StaticPhpCliBootstrapOutput`, `StaticPhpCliBootstrapTools` and
  `StaticPhpCliCommandFailure`. `static_php_cli::SourceBuild`, with the
  `custom-build` feature, builds PHP from a static-php-cli checkout, as `ripht
  build craft.yml --spc <checkout>` does.
- Running a static-php-cli executable: `StaticPhpCliProvider`,
  `StaticPhpCliBuildPlan`, `ProviderCommandPlan`, `ProviderCommandCancellation`,
  `ProviderCommandExecution`, `ProviderCommandExecutionError`,
  `ProviderCommandOutcome`, `ProviderCommandOutput`, `CapturedBuildTool` and
  `resolve_macos_developer_tool`. Use `static_php_cli::SourceBuild`.
- Assembling a build from static-php-cli's output: `BuildAssembly`,
  `BuildStore::build` and `RuntimeBuildError`. Use
  `BuildTree::from_prefix_artifact`, then `BuildStore::install`.
- Publishing into a store without `BuildStore`: `BuildPublicationStore`,
  `BuildPublisher`, `BuildStage` and `RuntimePublicationError`. Use
  `BuildStore::install`.
- Activating a prefix: `activate_static_php_cli_prefix`,
  `StaticPhpCliPrefixActivation`, `StaticPhpCliPrefixActivationError` and
  `StaticPhpCliPrefixBackup`. `BuildStore::select` sets the default build.
- Custom limits for running a prefix's PHP: `StaticPhpCliProbeExecution`,
  `StaticPhpCliPrefix::open_with_execution` and
  `materialize_static_php_cli_prefix_with_execution`. Use
  `static_php_cli::Prefix::open` and `static_php_cli::materialize_prefix`, which
  allow 15 seconds and 1 MiB of output.
- `ResolvedArtifact::representation`, `ResolvedArtifact::replay_sha256` and
  `ResolvedArtifactRepresentation`. A build lock's JSON holds both fields.
- Error variants, under their old type names:
  - `BuildStoreError::Selector`. `BuildSelector::parse` returns
    `BuildSelectorError`.
  - `StaticPhpCliPrefixError::{InvalidActivationIdentity,
    InvalidProbeExecution}`. A prefix tree that cannot be verified is
    `UnverifiedTree`.
  - `StaticPhpCliLicenseError::{MultipleNoticesUnsupported, SummaryTooLarge,
    NoticeTooLarge}`.
  - `RuntimeAssemblyError::{BuildLock, ProviderOutput, Recipe}`.
  - `ProviderOutputError::{Plan, ReplayMismatch}`.
  - Every `ProviderExecutableError` but `UnsupportedHost`.
  - `ProviderPlanError::{BuildLockProviderMismatch, CraftManifestIo, Executable,
    InvalidProviderName, MissingReplayArtifact, RecipeTargetMismatch,
    ReplayArtifactDigestMismatch, ReplayArtifactRead,
    ReplayDirectoryDigestMismatch, ReplayRecipe, SourceOverridesRequireStaging,
    UnexpectedReplayArtifact, UnsupportedBuildTarget, WorkingDirectory}`.
- `ApplicationCache::remove_orphaned_stages`,
  `ApplicationManifest::php_extensions`, `BuildStore::show`,
  `BuildState::is_ready`, `BuildSelector::MINIMUM_LENGTH`,
  `BuildSelector::as_str` and `RuntimeRecipeBuilder::source_override`.
- `StaticPhpCliPrefix::{php_sha256, directives_sha256, loaded_extensions}`,
  `StaticPhpCliPlatformExecution::{timeout, shutdown_grace,
  output_limit_bytes}` and `StaticPhpCliPrefixIdentity::{schema_version,
  recipe_sha256, build_lock_sha256, tree_sha256, php_sha256, link_plan_sha256,
  directives_sha256, patched_files_sha256}`.

### Added

- `BuildStoreListing::unrecognized` reports entries inside a build store that
  Ripht did not create.
- `CleanLeftoverOutcome::NotRemoved { reason }` (code `"not_removed"`,
  `CleanLeftoverOutcome::reason`) reports a PHP link that `BuildStore::clean`
  could not remove. It cleans the rest.
- `BuildPublicationStoreError::UnsupportedPlatform` (code
  `"store_unsupported"`).
- `static_php_cli::CraftImportError::UnsupportedExtension { name }`.
- `static_php_cli::LicenseError::FileTooLarge { path, limit }`.
- `static_php_cli::SourceError::{Git, Commit, Digest}`. `Git` holds Git's own
  error message.

### Changed

- Installs of the same build wait for each other and use the first one's result.
  Looking up a build never waits for an install.
- A library can have several license notice files, and an error names the
  library that failed.

### Fixed

- Listing, activation and cleanup work when the store holds files such as
  `.DS_Store`.
- An interrupted change to the store that wrote nothing yet no longer blocks
  later commands.
- Installing a build again whose directory became writable checks it and makes
  it read-only again.
- `BuildStore::clean` removes a build's `php/` link with the build, and fails
  before it removes anything when `php/` cannot be used.
- Looking up a build works while another process activates it.
- A damaged build already in the store is reported as `store_failed` with its
  directory, instead of as a fault of the new build.
- Staging accepts a directory whose timestamps are reset meanwhile, such as by a
  backup tool.
- A prefix whose PHP reads its settings from another directory than the recipe
  says is refused, also when the path only begins the same, such as
  `/etc/php8` for `/etc/php`.
- `ext-zend-opcache` is accepted as an extension name.
- On Windows, a file that cannot be read fails at once, and a failed metadata
  write leaves no partial file.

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
