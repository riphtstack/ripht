# Changelog

## [Unreleased]

### Added

- `[serve]` keys `connection_idle_timeout`, `max_connections`,
  `request_body_limit`, `request_body_budget`, `request_body_timeout`,
  `response_buffer_limit` and `response_buffer_budget`, and
  `[serve.trusted_proxies]` with `networks` and `headers`. Each has a
  `RIPHT_SERVE_*` variable and a `ConfigKey`.
- `Config::limits` returns them as `ServeLimits`, and
  `Config::trusted_proxy_networks` and `Config::trusted_proxy_headers` return
  the proxies. `ConfigOverrides` has the same three as fields, and `parse_size`
  and `parse_network` read a size and a network as `ripht.toml` does.
- `ConfigError::TrustedProxiesIncomplete` (`config_trusted_proxies_incomplete`)
  when only one of `networks` and `headers` is set.
- `Config::unknown_variables` lists unrecognized `RIPHT_*` environment
  variables.
- `ProjectRoot::declared` returns the project directory as it was given, with
  its links. For a link such as `current`, it follows the link to a new release.
- `ConfigSourceSite::described` says in words where a setting came from.
- `DotenvProblem` (`SpaceWithoutQuotes`, `TextAfterQuote`, `MissingQuote`,
  `UnknownEscape`, `NulByte`, `NotUtf8`) names what is wrong in a `.env` file.

### Changed

- **Breaking:** Merged `ripht_app::App` and `ProjectDescriptor` into
  `ripht_app::Project` (`ripht_app::Project` is what is on disk; `ripht::App`
  is the application you configure and run).
- **Breaking:** `RiphtConfig` -> `Config`; `[runtime] store` -> `[build] store`;
  `RIPHT_RUNTIME_STORE` -> `RIPHT_BUILD_STORE`; `ConfigOverrides::runtime_store`
  -> `build_store`. `Config::build_store` returns `Option<&Path>`: `None` when
  no store is set.
- **Breaking:** `PhpSelection::Builtin { explicit }` split into
  `PhpSelection::ExplicitBuiltin` and `PhpSelection::FallbackBuiltin`.
- **Breaking:** `ApplicationPlan::{require_console -> console_entrypoint,
  require_web -> web_entrypoint, descriptor -> project}`.
- **Breaking:** `VarError::NotUnicode` -> `VarError::NotUtf8`.
- **Breaking:** `Config::address()` returns `SocketAddr` instead of `&str` and
  accepts IP addresses or `localhost` with a port (other hostnames are
  refused).
- **Breaking:** `Config::write_timeout()` -> `Config::limits().write_timeout`;
  `ConfigOverrides::write_timeout` -> `ConfigOverrides::limits.write_timeout`.
- **Breaking:** `ConfigError` variants add structured fields (`Directory.path`,
  `UnknownKey.name`, `InvalidSection.name`, `InvalidValue.value`,
  `DuplicateEnvironment.variable`, `FrontControllerOutsidePublic.public_root`);
  values set in Rust code report source `code`.
- `ConfigError::InvalidValue` shows the refused value, except a path, a PHP
  build's name or a trace pattern. A file with several mistakes reports the
  first one in it.
- **Breaking:** `PsrRoot` replaces `Psr0Root` and `Psr4Root`;
  `EnvVarInputError::{InvalidDotenvName, InvalidDotenvValue}` replace
  `EnvVarInputError::InvalidFileEncoding`.
- **Breaking:** `locate_composer_from` takes only the directory, and skips a
  directory named `composer.json`.
- **Breaking:** `DiscoveryError::ResolveCurrentDirectory` holds the `io::Error`
  alone.
- **Breaking:** The text of `DiscoveryError` and `EnvVarsBuildError` holds the
  cause, and `source()` returns only a cause the text leaves out. A program that
  prints the whole chain prints each cause once.
- `ConfigError` messages write keys, directories and lines as plain text.
- `Project::discover` takes a path of only spaces as a directory with that name.
  An empty path is the current directory.
- When neither `[app] public` nor `[app] front_controller` is explicitly set,
  `Config` defaults to the first of `public`, `web`, `htdocs`, and `www`
  containing `index.php` (falling back to `public` / `public/index.php`).
- `ripht.toml` and an environment variable, CLI flag, or code override can each
  set one of `public` and `front_controller` as long as the resolved pair is
  valid.
- `ripht.toml` sections accept inline tables as well as standard TOML tables.
- `.env` parsing supports `export`, comments, quotes and escapes, multi-line
  values, `${NAME}` expansion, and UTF-8 byte-order marks, reporting file and
  line without printing variable names or secret values.
- `Redactor` hides `PHP_AUTH_USER`, `PHP_AUTH_PW`, and `PHP_AUTH_DIGEST` in
  full, and treats names ending in `pw` as sensitive.

### Removed

- **Breaking:** `ConfigOverrides::entry_script`,
  `ConfigError::ConflictingScripts` and `"config_scripts_conflict"`. Use
  `front_controller`, relative to the application root.
- **Breaking:** `ApplicationPlan::new`. Use `Project::into_plan`.
- **Breaking:** `ProjectRoot::try_from_path`. `Project::discover` and
  `Project::at` return the project, and `Project::root` its root.
- **Breaking:** `ComposerProject::declares_requirement`. Search
  `ComposerProject::requirements`.
- **Breaking:** `DotenvFile::source`, `DotenvFile::is_required`,
  `EntrypointPolicy::console_candidates` and
  `EntrypointPolicy::public_root_candidates`, which returned the values passed
  to the constructor.
- **Breaking:** `discover_from`, `ProjectDiscovery`, `ProjectSelection` and
  `ProjectCandidate`. `Project::discover` reads the Composer project at or above
  a directory, and `Project::at` reads the one in it.
- **Breaking:** `ComposerManifestMatch` and
  `DiscoveryError::CurrentDirectoryNotDirectory`.
- **Breaking:** `SourceIdentity`, `ApplicationPlan::with_source`,
  `ApplicationPlan::source` and four `PlanError` variants:
  `InvalidSourceFingerprint`, `InvalidSourceGeneration`, `SourceRootMismatch`
  and `SourceAlreadyAttached`.
- **Breaking:** `EnvVars::history` and `EnvVars::histories`. `EnvVars::get`
  returns the value in effect, and `EnvVar::source` the layer that set it.
- **Breaking:** `EnvVars::issues`, `EnvVarIssue`, `EnvVarIssueKind`,
  `EnvVarIssueSeverity`, `EnvVarsBuilder::issue`,
  `EnvVarsBuilder::duplicate_keys` and `DuplicateKeyPolicy`. A key set twice in
  a `.env` file keeps its later value.
- **Breaking:** `EnvVars::select`, `EnvVarSelection`, `EnvVarPattern`,
  `EnvVarsView` and `EnvVarInputError::InvalidPattern`. Filter
  `EnvVars::entries` instead.
- **Breaking:** `RiphtConfig::to_toml_string` and `ConfigError::NotPortable`.
  `Config::origin` names the layer that set a value.

### Fixed

- Console script detection checks `.php` case-insensitively.
- `[php.ini]` errors never print array values or sensitive directive values
  (including in `Debug`).
- Unclosed `${` sequences in `.env` files scan in linear time.
- On Windows, errors show a path as `C:\app` instead of `\\?\C:\app`.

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
