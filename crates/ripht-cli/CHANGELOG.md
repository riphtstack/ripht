# Changelog

## [0.4.0-beta.1] - Unreleased

### Added
- First release: the installed `ripht` command, which also runs as `php`.

### Fixed
- `ripht serve` gives PHP workers five seconds to finish active requests after Ctrl-C or SIGTERM. Subprocesses launched by PHP can still receive the signal. Send a second signal to force shutdown. If queued requests are dropped, Ripht reports the count and exits with an error. Workers from earlier Ripht releases can still stop active requests when the signal reaches them. Rebuild or re-download those PHP builds for graceful shutdown.
- Ctrl-C or SIGTERM during worker startup stops the server and reaps the workers before exit.
