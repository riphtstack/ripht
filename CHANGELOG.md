# Changelog

## [0.1.0-alpha.1] - unreleased

Initial alpha release of `ripht-server`, the reusable HTTP host and
worker-pool runtime for embedded PHP applications.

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

The published crate does not execute PHP by itself; the PHP bridge lives in
the unpublished `ripht-server-sapi` companion crate. The public API is alpha
and may change before a stable release.
