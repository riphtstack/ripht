# Changelog

## [Unreleased]

### Changed

- `App::discover` takes a path of only spaces as a directory with that name, not
  as the current directory. An empty path is still the current directory.
- **Breaking:** Merged `ripht_app::App` and `ProjectDescriptor` into
  `ripht_app::Project` (`ripht_app::Project` is what is on disk; `ripht::App`
  is the application you configure and run).
- **Breaking:** `RiphtConfig` -> `Config`; `[runtime] store` -> `[build] store`;
  `RIPHT_RUNTIME_STORE` -> `RIPHT_BUILD_STORE`; `ConfigOverrides::runtime_store`
  -> `build_store`; `Config::build_store(&self)` now returns `Option<&Path>`
  with no default `.ripht/runtime/default`.
- **Breaking:** `PhpSelection::Builtin { explicit }` split into
  `PhpSelection::ExplicitBuiltin` and `PhpSelection::FallbackBuiltin`.
- **Breaking:** `ApplicationPlan::{require_console -> console_entrypoint,
  require_web -> web_entrypoint, descriptor -> project}`.
- **Breaking:** `VarError::NotUnicode` -> `VarError::NotUtf8`.
- **Breaking:** `ConfigError` Display now formats keys, directories, and line
  locations with `Display` instead of `Debug` formatting.

### Removed

- `ConfigOverrides::entry_script`, `ConfigError::ConflictingScripts`, and
  `"config_scripts_conflict"`; use app-relative `front_controller`.

- `ApplicationPlan::new`. Use `App::into_plan`.
- `ProjectRoot::try_from_path`. `App::discover` and `App::at` return the root in
  `App::descriptor`.
- `ComposerProject::declares_requirement`. Search
  `ComposerProject::requirements`.
- `DotenvFile::source`, `DotenvFile::is_required`,
  `EntrypointPolicy::console_candidates` and
  `EntrypointPolicy::public_root_candidates`, which returned the values passed to
  the constructor.
- `discover_from`, `ProjectDiscovery`, `ProjectSelection` and
  `ProjectCandidate`. `App::discover` reads the Composer project at or above a
  directory, and `App::at` reads the one in it.
- `ComposerManifestMatch`. `locate_composer_from` takes only the directory, and
  skips a directory named `composer.json`.
- `DiscoveryError::CurrentDirectoryNotDirectory`, and the path in
  `DiscoveryError::ResolveCurrentDirectory`, which holds the `io::Error` alone.
- `SourceIdentity`, `ApplicationPlan::with_source`, `ApplicationPlan::source`
  and four `PlanError` variants: `InvalidSourceFingerprint`,
  `InvalidSourceGeneration`, `SourceRootMismatch` and `SourceAlreadyAttached`.
  Nothing read a plan's source identity.
- `EnvVars::history` and `EnvVars::histories`. `EnvVars::get` returns the value
  in effect, and `EnvVar::source` the layer that set it.
- `EnvVars::issues`, `EnvVarIssue`, `EnvVarIssueKind`, `EnvVarIssueSeverity`,
  `EnvVarsBuilder::issue`, `EnvVarsBuilder::duplicate_keys` and
  `DuplicateKeyPolicy`. A key set twice in a `.env` file keeps its later value.
- `EnvVars::select`, `EnvVarSelection`, `EnvVarPattern`, `EnvVarsView` and
  `EnvVarInputError::InvalidPattern`. Filter `EnvVars::entries` instead.
- `RiphtConfig::to_toml_string` and `ConfigError::NotPortable`.
  `RiphtConfig::origin` names the layer that set a value.

## [0.4.0-beta.13] - 2026-12-28

### Changed

- `Redactor::is_sensitive_key` recognizes camelCase names such as `accessToken`,
  names that end in `password`, such as `PGPASSWORD`, and `passwd`,
  `passphrase` and `cookies`.

### Security

- `Redactor` hides the value of every name `is_sensitive_key` recognizes, in
  assignments, JSON, SQL, HTTP headers, query strings and PHP output, and every
  URL password on a line. Previously, it missed names such as `REDIS_PASSWORD`
  and `APP_KEY`, and all JSON values.

## [0.4.0-beta.12] - 2026-12-27

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.11] - 2026-12-27

### Added
- `App::at` reads the Composer project in a directory, and never one above it.

### Fixed
- On Windows, `ConfigBuilder` accepts an entry script, and
  `RiphtConfig::to_toml_string` writes a front controller read from
  `ripht.toml`. Both used to be refused for the `\` between directory and file.

## [0.4.0-beta.10] - 2026-12-26

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.9] - 2026-12-26

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.8] - 2026-12-26

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.6] - 2026-12-21

### Added
- `ConfigKey::WriteTimeout`: `[serve] write_timeout` in `ripht.toml`, or
  `RIPHT_SERVE_WRITE_TIMEOUT`, a whole number of `ms`, `s`, `m` or `h`, read by
  `parse_duration`. `RiphtConfig::write_timeout` returns it, unset by default,
  and `ConfigOverrides::write_timeout` sets it from the command line or Rust.
  Zero, a fraction of a millisecond and a value past the clock range are
  refused, and `to_toml_string` writes it back.

### Changed
- **Breaking:** `ConfigKey` is `#[non_exhaustive]`; a match on it outside this
  crate needs a wildcard arm.

## [0.4.0-beta.5] - 2026-12-20

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.4] - 2026-12-18

### Added
- `[php.ini]` in `ripht.toml`: a table of INI directives and string values.
  `RiphtConfig::php_ini` yields each entry with its origin,
  `RiphtConfig::with_php_ini` sets one as a Rust override, and
  `ConfigOverrides::php_ini` sets them from the command line, where they win
  over Rust overrides, or from Rust. `to_toml_string` writes the table back.
  A nested or inline table names its entries by their dotted path, so
  `opcache.enable = "1"` sets `opcache.enable`.
- `ConfigError::PhpIniNotString`, code `config_php_ini_not_string`: a value
  that is not a string, refused naming the directive with its value quoted.
- `PlanError::PhpIniWithoutConfig`: an application plan for an app with INI
  entries and no loaded configuration.

### Changed
- **Breaking:** the default `[serve] address` is `127.0.0.1:8747` instead of
  `127.0.0.1:8080`.

## [0.4.0-beta.3] - 2026-12-13

### Added
- First release: PHP application discovery and immutable project metadata.
