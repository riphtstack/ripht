# Changelog

## [0.4.0-beta.4] - Unreleased

### Added
- Worker templates: `TemplateInit`, `TemplateCommand` (`fork`, `kill`) and
  `TemplateEvent` (`ready`, `startup_failed`, `forked`, `fork_failed`,
  `exited`), `WORKER_TEMPLATE_ENV` and `FORK_DESCRIPTORS`. A template is a
  worker started with a Unix socket on stdin; it starts PHP once and forks each
  worker, sending the worker's request and response streams by `SCM_RIGHTS`
  with the fork. A forked worker reads no `WorkerInit`.
- `WireTraceNode::started_ns`, each call's start as an offset from the trace's
  start, and `WorkerResponseFrame::Trace`'s `started_unix_ns`, the Unix time
  that start was read at.
- `WorkerInputFrame::Request`'s `trace`: false when the host's sampling left
  the request out, and `WorkerInputFrame::untraced` sets it.
- `WorkerInputFrame::Configure`'s `capture_types`, and the `Trace` frame's
  `types`: one `TraceFunctionTypes` per function, with `TraceTypeSet`s of
  `TraceValueKind`s and class names.

### Changed
- **Breaking:** `PROTOCOL_VERSION` is 11 and `WORKER_TOKEN` is `worker-v11`. A
  worker may send `WorkerStartupFailed` in place of `WorkerReady`, then exit;
  `WorkerStartupFailed::validate` checks it as `WorkerReady::validate` does.

## [0.4.0-beta.3] - 2026-12-13

### Added
- First release: the versioned wire contract between Ripht hosts and PHP workers (internal).
