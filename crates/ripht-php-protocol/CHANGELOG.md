# Changelog

## [0.4.0-beta.4] - Unreleased

### Added
- Worker templates: `TemplateInit`, `TemplateCommand` (`fork`, `kill`) and
  `TemplateEvent` (`ready`, `startup_failed`, `forked`, `fork_failed`,
  `exited`), `WORKER_TEMPLATE_ENV` and `FORK_DESCRIPTORS`. A template is a
  worker started with a Unix socket on stdin; it starts PHP once and forks each
  worker, sending the worker's request and response streams by `SCM_RIGHTS`
  with the fork. A forked worker reads no `WorkerInit`.

### Changed
- **Breaking:** `PROTOCOL_VERSION` is 10 and `WORKER_TOKEN` is `worker-v10`. A
  worker may send `WorkerStartupFailed` in place of `WorkerReady`, then exit;
  `WorkerStartupFailed::validate` checks it as `WorkerReady::validate` does.

## [0.4.0-beta.3] - 2026-12-13

### Added
- First release: the versioned wire contract between Ripht hosts and PHP workers (internal).
