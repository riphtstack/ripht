# Changelog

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
