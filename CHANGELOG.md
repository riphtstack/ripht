# Changelog

## [0.1.0-alpha.1] - unreleased

Initial alpha release of `ripht-host`, the PHP-first HTTP host and worker-pool
runtime. (Released under the name `ripht-server`; the crate was renamed to
`ripht-host` when the host became PHP-only.)

- Static file serving under a capability-held public root: byte ranges,
  conditional requests, and precompressed (`br`/`gzip`/`zstd`) selection.
- `ServeResolver` request-to-plan policy: front-controller and script-file
  modes, try-files, directory indexes, hidden-file and symlink policies.
- Framed worker protocol types and validation (`WorkerInputFrame`,
  `WorkerResponseFrame`, handshake, versioned `PhpRequestFrame`).
- Worker-pool supervision primitives: bounded admission, exact process
  generations, restart and recycle policies, deadline-driven shutdown.
- `host_router` / `HostRuntime` HTTP dispatch with the `RuntimeAdapter`
  seam for projecting requests into application worker payloads.
- Direct-worker RSS supervision: the supervisor observes each worker process's
  resident set size and recycles one that exceeds its budget, so a leaking
  application is bounded by the host rather than by the request count.
  Configured through `WorkerMemoryPolicy`. Observation is scoped to the host's
  own direct children and fails open — missing or ambiguous process evidence
  leaves a worker bound rather than rebinding it to the wrong PID.

The published crate does not execute PHP by itself; the PHP bridge lives in
the unpublished `ripht-php-worker` companion crate. The public API is alpha
and may change before a stable release.
