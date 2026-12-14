# Changelog

## [0.4.0-beta.4] - Unreleased

### Added
- Release builds, the installer and `ripht use` downloads for macOS x86_64
  and Linux glibc arm64.

### Changed
- **Breaking:** `ripht serve` listens on `127.0.0.1:8747` by default instead
  of `127.0.0.1:8080`. `[serve] address` in `ripht.toml` overrides it.
- **Breaking:** the PHP 8.5 build that comes with Ripht no longer includes
  Swoole; no PHP build Ripht ships does. A recipe that adds `swoole` still
  builds but is unsupported: it leaks the request's STDOUT and STDERR copies on
  every request, and Swoole's coroutine callbacks are refused.
- A PHP build made by an older Ripht is refused when selected, with the
  `ripht use` command that replaces it. `ripht setup`, `ripht use` and
  `ripht add` replace a build of the same name made by an older Ripht, and the
  default moves with it; `ripht setup --json` reports `replaced`.
- `ripht builds` marks builds made by an older Ripht (`made_by_older_ripht` in
  JSON). A build made by a newer Ripht is refused and never replaced.

## [0.4.0-beta.3] - 2026-12-13

### Added
- First release: the installed `ripht` command, which also runs as `php`.

### Fixed
- `ripht serve` gives PHP workers five seconds to finish active requests after Ctrl-C or SIGTERM. Subprocesses launched by PHP can still receive the signal. Send a second signal to force shutdown. If queued requests are dropped, Ripht reports the count and exits with an error. Workers from earlier Ripht releases can still stop active requests when the signal reaches them. Rebuild or re-download those PHP builds for graceful shutdown.
- Ctrl-C or SIGTERM during worker startup stops the server and reaps the workers before exit.
