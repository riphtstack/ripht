# Changelog

## [0.4.0-beta.15] - 2026-12-29

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.14] - 2026-12-29

### Breaking changes

- `[runtime] store` in `ripht.toml` is `[build] store`, and
  `RIPHT_RUNTIME_STORE` is `RIPHT_BUILD_STORE`. `Config::build_store` returns
  `Option<&Path>`: `None` when no store is set.
- `Config::address` returns a `SocketAddr` instead of a `&str`. It accepts an IP
  address or `localhost` with a port and refuses other hostnames.
- `parse_duration` returns `Result<Duration, ValueError>` and takes at most
  `1000000h`.
- `ConfigError` has new fields: `Directory.path`, `UnknownKey.name`,
  `InvalidSection.name`, `DuplicateEnvironment.variable`,
  `FrontControllerOutsidePublic.public_root`, and `InvalidValue.value`, `entry`
  and `expected`. The `site` of `InvalidValue` is boxed. Its text shows the
  refused value or list entry, except a path, a PHP build's name or a trace
  pattern, and the maximum of a value that is too large.
- `locate_composer_from` takes only the directory, and skips a directory named
  `composer.json`.
- `DiscoveryError::ResolveCurrentDirectory` holds the `io::Error` alone.
- The text of `DiscoveryError` and `EnvVarsBuildError` holds the cause, and
  `source()` returns only a cause the text leaves out. A program that prints the
  whole chain prints each cause once.

#### Renamed or replaced

| Old | New |
| --- | --- |
| `App`, `ProjectDescriptor` | `Project`, which is what is on disk |
| `RiphtConfig` | `Config` |
| `RiphtConfig::runtime_store_path` | `Config::build_store` |
| `RiphtConfig::write_timeout` | `Config::limits`, field `write_timeout` |
| `ConfigOverrides::runtime_store` | `ConfigOverrides::build_store` |
| `ConfigOverrides::entry_script` | `ConfigOverrides::front_controller`, relative to the application root |
| `ConfigOverrides::write_timeout` | `ConfigOverrides::limits`, field `write_timeout` |
| `PhpSelection::Builtin { explicit }` | `PhpSelection::ExplicitBuiltin`, `PhpSelection::FallbackBuiltin` |
| `ApplicationPlan::new` | `Project::into_plan` |
| `ApplicationPlan::descriptor` | `ApplicationPlan::project` |
| `ApplicationPlan::require_console` | `ApplicationPlan::console_entrypoint` |
| `ApplicationPlan::require_web` | `ApplicationPlan::web_entrypoint` |
| `Psr0Root`, `Psr4Root` | `PsrRoot` |
| `VarError::NotUnicode` | `VarError::NotUtf8` |
| `EnvVarInputError::InvalidFileEncoding` | `EnvVarInputError::InvalidDotenvName`, `EnvVarInputError::InvalidDotenvValue` |

#### Removed

- `ConfigError::ConflictingScripts` with its code `config_scripts_conflict`.
- `RiphtConfig::to_toml_string` and `ConfigError::NotPortable`. `Config::origin`
  names the layer that set a value.
- `discover_from`, `ProjectDiscovery`, `ProjectSelection`, `ProjectCandidate`,
  `ComposerManifestMatch` and `DiscoveryError::CurrentDirectoryNotDirectory`.
  `Project::discover` reads the Composer project at or above a directory,
  `Project::at` reads the one in it, and `locate_composer_from` only finds it.
- `ProjectRoot::try_from_path`. `Project::root` returns a project's root.
- `ComposerProject::declares_requirement`. Search
  `ComposerProject::requirements`.
- `DotenvFile::source`, `DotenvFile::is_required`,
  `EntrypointPolicy::console_candidates` and
  `EntrypointPolicy::public_root_candidates`, which returned the values passed
  to the constructor.
- `SourceIdentity`, `ApplicationPlan::with_source`, `ApplicationPlan::source`
  and four `PlanError` variants: `InvalidSourceFingerprint`,
  `InvalidSourceGeneration`, `SourceRootMismatch` and `SourceAlreadyAttached`.
- `EnvVars::history` and `EnvVars::histories`. `EnvVars::get` returns the value
  in effect, and `EnvVar::source` the layer that set it.
- `EnvVars::issues`, `EnvVarIssue`, `EnvVarIssueKind`, `EnvVarIssueSeverity`,
  `EnvVarsBuilder::issue`, `EnvVarsBuilder::duplicate_keys` and
  `DuplicateKeyPolicy`. A key set twice in a `.env` file keeps its later value.
- `EnvVars::select`, `EnvVarSelection`, `EnvVarPattern`, `EnvVarsView` and
  `EnvVarInputError::InvalidPattern`. Filter `EnvVars::entries` instead.

### Added

- `[serve]` keys `request_timeout`, `connection_idle_timeout`,
  `max_connections`, `request_body_limit`, `request_body_budget`,
  `request_body_timeout`, `response_buffer_limit` and `response_buffer_budget`,
  and `[serve.trusted_proxies]` with `networks` and `headers`. The two limits
  take at most `128M` (`MAX_BODY_BYTES`). Each key has a `RIPHT_SERVE_*`
  variable and a `ConfigKey`.
- `Config::limits` returns them as `ServeLimits`, and
  `Config::trusted_proxy_networks` and `Config::trusted_proxy_headers` return
  the proxies. `ConfigOverrides` has the same three as fields.
- `parse_size`, `parse_count` and `parse_network` read a value as `ripht.toml`
  does. `ValueError` (`Invalid`, `TooLarge`) says why one was refused.
- `ConfigError::TrustedProxiesIncomplete` (`config_trusted_proxies_incomplete`)
  when only one of `networks` and `headers` is set.
- `Config::unknown_variables` lists the environment variables that start with
  `RIPHT_APP_`, `RIPHT_PHP_` or `RIPHT_SERVE_` and that Ripht does not read.
- `ProjectRoot::declared` returns the project directory as it was given, with
  its links. For a link such as `current`, it follows the link to a new release.
- `ConfigSourceSite::described` says in words where a setting came from. The
  site of a value set in Rust code is `code`.
- `DotenvProblem` (`SpaceWithoutQuotes`, `TextAfterQuote`, `MissingQuote`,
  `UnknownEscape`, `NulByte`, `NotUtf8`) names what is wrong in a `.env` file.

### Changed

- When `[app] public` is not set, the public directory is the first of `public`,
  `web`, `htdocs` and `www` that contains `index.php`, or `public`.
- `ripht.toml` can set one of `public` and `front_controller` and an environment
  variable, a flag or Rust code the other, as long as the pair is valid.
- `ripht.toml` sections can be inline tables. A file with several mistakes
  reports the first one in it.
- `.env` files can use `export`, comments, quotes and escapes, multi-line
  values, `${NAME}` and a UTF-8 byte-order mark. An error names the file and
  line and never prints a variable's name or value.
- `Redactor` hides `PHP_AUTH_USER`, `PHP_AUTH_PW` and `PHP_AUTH_DIGEST` in full,
  and treats names ending in `pw` as sensitive.
- `Project::discover` takes a path of only spaces as a directory with that name.
  An empty path is the current directory.

### Fixed

- A console script is found by its `.php` extension in any letter case.
- `[php.ini]` errors, `Debug` output included, never print array values or the
  values of sensitive directives.
- An unclosed `${` in a `.env` file no longer makes reading it slow.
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
