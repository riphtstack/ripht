# Changelog

## [0.4.0-beta.4] - Unreleased

### Changed
- **Breaking:** `PROTOCOL_VERSION` is 9 and `WORKER_TOKEN` is `worker-v9`. A
  worker may send `WorkerStartupFailed` in place of `WorkerReady`, then exit;
  `WorkerStartupFailed::validate` checks it as `WorkerReady::validate` does.

## [0.4.0-beta.3] - 2026-12-13

### Added
- First release: the versioned wire contract between Ripht hosts and PHP workers (internal).
