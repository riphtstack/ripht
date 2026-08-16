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
- Function-call traces from PHP workers. A traced request emits a
  `ripht::trace` event carrying the call tree, correlated to its access event by
  request id and rendered through the same `--log-format` profiles. The tree
  arrives on its own protocol frame, ordered before completion, with names held
  once and indexed rather than repeated per call; an over-budget trace is
  trimmed and reports the count rather than failing the frame.
- `host_router` / `HostRuntime` HTTP dispatch with the `RuntimeAdapter`
  seam for projecting requests into application worker payloads.
- Direct-worker RSS supervision: the supervisor observes each worker process's
  resident set size and recycles one that exceeds its budget, so a leaking
  application is bounded by the host rather than by the request count.
  Configured through `WorkerMemoryPolicy`. Observation is scoped to the host's
  own direct children and fails open — missing or ambiguous process evidence
  leaves a worker bound rather than rebinding it to the wrong PID.

- Trusted-proxy projection: `TrustedProxies` rewrites a request to reflect what
  a trusted peer reports, gated on both the peer's address and an explicit
  allowlist of which forwarded headers that deployment's proxy actually owns.
  `x-forwarded-for` is read from the right, discarding hops that are themselves
  trusted, because the common proxy configurations append rather than replace
  and the leftmost entry is therefore whatever the client chose to send. A
  forwarded authority carrying userinfo is refused, as are repeated field lines
  and lists in the three single-value headers. Without this a host behind nginx
  attributed every request to the proxy.
- `HostRouterConfig::with_status_body`: a host whose status shape is part of
  its own product contract renders the document while the engine keeps the
  route — the request id, the access observation, and answering without an
  admission permit so status still reports while the pool is saturated.
- The host no longer recognizes any particular runtime producer. `serve` and
  `doctor` accept any structurally valid generation, and the `runtime build`
  subcommand and its provider probe are gone; a generation is validated by its
  contents rather than by who wrote it. Workers are spawned with a single
  `RIPHT_WORKER` token rather than a producer-specific one.
- `expose_php` is off by default, so `X-Powered-By` is not generated rather
  than stripped afterwards. A host that wants it back sets its own ini entry.

The published crate does not execute PHP by itself; the PHP bridge lives in
the unpublished `ripht-php-worker` companion crate. The public API is alpha
and may change before a stable release.
