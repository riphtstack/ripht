# Changelog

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
