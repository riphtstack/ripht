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
- `HostRouterConfig::status_path` returns the configured status route, so code
  that composes routes beside the host can avoid it.
- `MountPrefix` and `RouteMount`: a validated path prefix paired with an axum
  router. A prefix starts with `/`, has no empty segment, no `.` or `..`
  segment, and no trailing `/`, and contains only RFC 3986 unreserved ASCII
  characters and `/`, so `{ } * : ? # %`, whitespace, control characters, and
  non-ASCII are refused at construction. `MountPrefix::overlaps` compares whole
  segments, so `/api` and `/api/v1` overlap and `/api` and `/api-v2` do not. Its
  argument is not validated: it must be a non-empty absolute path, and the empty
  string and `/` never overlap. The struct-like variants of `MountPrefixError`
  and `RouteMountError` are `#[non_exhaustive]`, so match them with `..`.
- `ServerBuilder::mount` serves a `RouteMount` beside the PHP application and
  may be called repeatedly. Mounts are applied before `router_transform` runs,
  so a transform sees every mounted route.
- `ServerBuilder::start` validates every mount before it binds the listener or
  spawns a worker: whole-segment overlap between mounts, overlap with the status
  path, and a dry-run nest whose axum panic becomes `RouteMountError::Nesting`
  with axum's message. Failures return the new `ServeError::RouteMount`. Under
  `panic = "abort"` the dry-run cannot convert the panic and the process aborts.

- Worker protocol v7: the host speaks `worker-v7` and refuses a worker whose
  handshake reports another protocol version. `WorkerReady` carries a new opaque
  `extensions` fingerprint that the host compares against
  `WorkerCommand::extension_fingerprint`.
- Host request port: a worker's `HostRequest` frame is consumed by the worker
  transport, answered with one `HostReply`, and never forwarded to a
  `RuntimeAdapter`. `ResponseSequence` accepts a host request in every phase
  before `RequestDone` without moving the phase; after `RequestDone` it is a
  `ProtocolError::FrameOrder`. A host request with call id `0` or above
  `MAX_HOST_CALL_ID` is a `ProtocolError::HostCallId`. A host request frame longer than
  `HOST_REQUEST_FRAME_LIMIT` is a `ProtocolError::FrameTooLarge` and retires the
  worker. The transport waits for each answer inside the request deadline and
  the cancellation select, and the port answers within
  `min(1 s, remaining request time / 2)`: a congested supervisor becomes a typed
  `Deferred` decision instead of a stalled request.
- Status via PHP: `HostRequestKind::Status` is answered from the latest host
  snapshot with the phase, whether work is admitted, the queue depth, worker
  counts by state, and the background failure count. It carries no process id,
  generation, slot, or cursor.
- Drain via PHP: `HostRequestKind::Drain` stops listener acceptance and begins a
  graceful shutdown with the pool's `shutdown_grace` as the soft deadline and
  twice it as the hard deadline. A zero grace cancels immediately, the request
  that asked included. The first answer to reach a terminal outcome is
  remembered for the life of the host, so a repeat returns it; a deferral is not
  remembered. A drain that finds the host already draining answers `Accepted`,
  and one that finds it past draining answers `ShuttingDown`, without sending a
  shutdown, so an operator's reason and deadlines stay as they were. A drain that
  races a shutdown into the supervisor is stopped there and changes nothing.
- Recycle via PHP: `HostRequestKind::RecycleWorker` marks the requesting worker's
  own generation for replacement. The request finishes on that worker, the pool
  then recycles it (a memory retirement pending on the same slot still wins),
  and the replacement starts even under `RestartPolicy::Never`. The mark is
  addressed by the lease's exact worker identity and request id, so a stale
  generation or a finished request is refused with `StaleIdentity`. The
  supervisor answers it without waiting on the busy worker slot
  (`ControlCommand::RecycleWorker`, crate-private).
- `WorkerCommand::extension_fingerprint` sets the engine-extension fingerprint a
  worker must report, and `WorkerCommand::expected_extension_fingerprint` reads
  it back. The default is the empty string, which requires a worker that links
  no extensions. The worker-spawn handshake compares the value against
  `WorkerReady::extensions` byte for byte, beside the runtime-identity check,
  and stops and reaps a worker that differs. The string is opaque to the host.
- `RuntimeError::ExtensionMismatch { expected, actual }`: the typed refusal for
  a worker whose reported extension fingerprint differs from the command's. Its
  `Display` reads `worker extension mismatch: expected "...", reported "..."`
  and prints at most 128 characters of each fingerprint. A worker that reports
  more than `MAX_EXTENSION_FINGERPRINT_LEN` (4096) bytes is refused by
  `WorkerReady::validate` with `ProtocolError::FieldTooLong`.

- `RuntimeBundle::load_current` leases the generation `current` names before it
  validates it: a shared `flock` on the generation directory that keeps
  `RuntimeStore::gc` from retiring the generation while any clone of the bundle
  is alive. It refuses a generation directory whose name is not 64 lowercase hex
  characters and a tree that is not frozen read-only. The lock is on a
  close-on-exec descriptor, so a worker that outlives its host runs without a
  lease. `RuntimeBundleError::Lease` replaces `InvalidCurrentTarget`,
  `CurrentEscapesStore`, and `InvalidCurrentLayout`.

- Typed extension records. The runtime profile records the extensions the
  provider compiled into the static runtime as `BuiltExtension` values: a
  `PhpExtensionName`, an `ExtensionOrigin` (`Builtin` when the extension is
  compiled from the PHP source tree, `ThirdParty` when it has its own
  digest-pinned `ExtensionArtifact`), why it is present (`ExtensionSource`,
  which gains a `Dependency` variant for an extension only another one needs),
  and a version. New exports: `PhpExtensionName`, `PhpExtensionNameError`,
  `BuiltExtension`, `BuiltExtensions`, `ExtensionOrigin`, and
  `ExtensionArtifact`. `PhpExtensionName` is the one validated spelling of an
  extension name and replaces the extension-name validators the profile and the
  provider reader each carried. It implements `Borrow<str>`, so a
  `BTreeSet<PhpExtensionName>` answers `contains("swoole")`.
- Breaking, alpha: `RuntimeProfileMetadata::extensions()` returns
  `&BuiltExtensions` where it returned `&ResolvedExtensions`, and
  `ResolvedExtension::name()` returns `&PhpExtensionName` where it returned
  `&str`. `CanonicalExtensionNameError` is no longer exported, and
  `normalize_extension_name` is private to `ripht-runtime-manifest`; construct a
  `PhpExtensionName` and handle `PhpExtensionNameError` instead.
- `RUNTIME_PROFILE_METADATA_SCHEMA_VERSION` is 5 (was 4) and the build lock
  schema, `RESOLVED_BUILD_LOCK_SCHEMA_VERSION` in `ripht-build`, is 4 (was 3).
  A profile or lock of another schema version is refused with
  `UnsupportedSchemaVersion`, and every profile and lock digest changes, so a
  runtime built before the bump is rebuilt rather than migrated.

The published crate does not execute PHP by itself; the PHP bridge lives in
the unpublished `ripht-php-worker` companion crate. The public API is alpha
and may change before a stable release.
