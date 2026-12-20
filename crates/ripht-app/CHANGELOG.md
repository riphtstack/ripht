# Changelog

## [0.4.0-beta.5] - Unreleased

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
