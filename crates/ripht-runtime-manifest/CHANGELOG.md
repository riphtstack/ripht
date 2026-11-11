# Changelog

## [0.3.0-beta.1] - Unreleased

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
