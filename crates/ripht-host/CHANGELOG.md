# Changelog

## [Unreleased]

### Added

- `HostRouterConfig::request_body_budget`,
  `HostRouterConfig::request_body_timeout`, and
  `HostRouterConfig::trusted_proxies`.
- `RequestOutcome::RequestBodyBudgetExhausted`
  (`"request_body_budget_exhausted"`).
- `HostCallNameError` (with `reason()`).
- `LaunchError::RuntimeStopped` when launching a managed service on a stopped
  Tokio runtime.
- Static serving allows files under top-level `/.well-known/` while still
  blocking hidden entries inside it.
- Structured debug log event `response.header_dropped` (field `header`) on
  `ripht::server` and `service.accept_failed` (fields `run_id`, `error`) on
  `ripht::service`.

### Changed

- **Breaking:** Worker protocol 12: the host refuses a worker or template from
  protocol 11.
- **Breaking:** Cargo feature `runtime-bundle` -> `php-build`.
- **Breaking:** `ripht_host::ServerControl` -> `HostControl`.
- **Breaking:** `ControlSnapshot` -> `ShutdownSnapshot` (`generation` ->
  `revision`); `ControlError` -> `ShutdownError` (`GenerationExhausted` ->
  `RevisionExhausted`); `ShutdownPhase::Cancelling` -> `Canceling`
  (`"canceling"`). Merged `HostSnapshotState` into `ShutdownPhase` (use
  `HostSnapshot::phase()` and `ShutdownPhase::{admits_work, is_terminal}`).
- **Breaking:** `RequestOutcome::Cancelled` -> `Canceled` (`"canceled"`);
  `HostFact::RequestTrace` -> `RequestTraced` (`request_trace` ->
  `request_traced`); `PhpExecutionReport::php_success` -> `succeeded`; log
  field `slot` -> `slot_id`; new field `trace_revision`; `"cancelling"` /
  `"cancelled"` -> `"canceling"` / `"canceled"`.
- **Breaking:** `TraceSelection` -> `TracePatterns` (`new()` empty builder,
  `include()`, `exclude()`, `capture_types()`, plus `from_lists()`);
  `set_trace_selection` -> `set_trace_patterns`; `ServerBuilder::trace_selection`
  -> `trace_patterns`.
- **Breaking:** `RuntimeError::{RequestCancelled -> RequestCanceled,
  Control -> Shutdown, TraceSelectionGenerationExhausted ->
  TraceRevisionExhausted, TraceSelectionDelivery { generation, .. } ->
  TraceDelivery { revision, .. }}`.
- **Breaking:** `WorkerExit::Recycle` -> `Recycled` (`recycle` ->
  `recycled`); `PoolConfigError::InvalidIdleTimeout` -> `IdleTimeoutRequired`.
  Worker `generation` stays exclusively for worker processes.
- **Breaking:** `ResolverConfig::{entry -> front_controller, router ->
  router_script, try_files: Vec<String> -> Vec<TryFile>}` (`TryFile::{Path,
  Directory, FrontController}`); dropped `"/index.php"` and
  `ResolverBuildError::UnsupportedTryFile`.
- **Breaking:** `RouterPlan::then_script` -> `runs_script_on_decline`;
  `ResolverBuildError::{Entry* -> FrontController*, RouterNotAFile ->
  RouterScriptNotAFile}` and variant fields `entry` -> `front_controller`,
  `router` -> `router_script`.
- **Breaking:** `HostRouterConfig::status_route` -> `with_status_path`;
  `Connection::tls` -> `is_tls`; `HostCalls::handler` -> `register`;
  `HeldStreamsError::Queue` -> `QueueTooLarge`; `ServeError::AddressRequired`
  -> `ListenerRequired`; `ProxyNetworkError::addr` -> `address`.
- **Breaking:** `MountPrefixError::code()` and `RouteMountError::code()` now
  return `snake_case` instead of dot-separated names.
- **Breaking:** `PhpBuild::check_link_plan_schema` -> `ensure_link_plan_schema`;
  `PhpBuildError::LicenseBundle` -> `LicenseNotices`; `PhpBuildError::code()`
  and `ALL_CODES` renamed from `runtime_*` to `build_*` (in lockstep with CLI
  error codes).
- **Breaking:** `child_output::{Cancel -> CancelSignal, Woken -> OutputWait,
  Woken::Cancelled -> OutputWait::Canceled}`.
- **Breaking:** `ProcessLaunch::captured` -> `captures_output`;
  `ProcessOutputBatch::{known -> is_known, captured -> is_captured, more ->
  has_more}`; `FailureCredentials::generation` -> `run_id`;
  `CapabilityError::receiver_consumed` -> `is_receiver_consumed`.
- **Breaking:** Dropped `ManagedService*` prefix across all 21 exports in
  `managed_service`; `Service::controller` -> `control`; `Control::generation`
  -> `run_id`; `Status::generation` -> `run_id` (`forced` unchanged).
- **Breaking:** Managed-service endpoint protocol v2 -> v3 with version-first
  decoding in both directions: `"generation"` -> `"run_id"`,
  `ErrorCode::WrongGeneration` -> `WrongRunId` (`"wrong_run_id"`),
  `Command::Stop`, `Client::request_stop(managed_service::Stop)`,
  public `service_endpoint::ErrorCode` on `ClientError::Remote`,
  `EndpointError::RunIdMismatch { reserved, control }`,
  `RIPHT_MANAGED_SERVICE_ADDR` -> `RIPHT_MANAGED_SERVICE_ADDRESS`, and
  `ENDPOINT_GENERATION_ENV` (`RIPHT_MANAGED_SERVICE_GENERATION`) ->
  `ENDPOINT_RUN_ID_ENV` (`RIPHT_MANAGED_SERVICE_RUN_ID`).
- **Breaking:** `watch` renames: `FilesystemKind` -> `FilesystemEventKind`,
  `FilesystemEvent::rescan` -> `needs_rescan`, `WatchError` -> `Error`,
  `WatchMode` -> `Mode`, `FilesystemWatcher::recommended` -> `native`,
  `WatchChangeKind` -> `ChangeKind`, `WatchChange` -> `Change`, `WatchBatch` ->
  `Batch` (`events` -> `changes`, `rescan` -> `needs_rescan`), and
  `WatchBatcher` -> `Batcher`.
- **Breaking:** Re-exported `ripht-build` and `ripht-runtime-manifest` build
  store, profile, and error names; `PhpBuildError` codes renamed from
  `runtime_*` to `build_*` (including `runtime_built_by_older_ripht` ->
  `build_from_older_ripht` and `runtime_built_by_newer_ripht` ->
  `build_from_newer_ripht`).
- **Breaking:** `HostCalls::register` returns `Result<(), HostCallNameError>`
  and refuses names PHP cannot call.
- **Breaking:** `PhpResponseEvent::Head` carries header values as raw bytes
  (`Vec<(String, Vec<u8>)>`).
- **Breaking:** `ProcessRegistryError::{Capture, Wait, GroupSignal, Cleanup}`
  carry structured `program`, `pid`/`identity`, and `source` fields and name
  the program and process ID in their messages.
- Request bodies are read before acquiring a worker or queue slot, bounded by a
  shared `request_body_budget` (default 4× `request_body_limit`); exhausting the
  budget answers `503` with `Retry-After: 5`.
- The request timeout starts after the request body finishes arriving.
- A client that stalls for `request_body_timeout` (default 60 s) receives `408`;
  when another upload is refused for lack of budget, any upload that has not
  received another hundredth of `request_body_limit` within five times
  `request_body_timeout` ends with `408`.
- `HostRouterConfig::response_buffer_budget` defaults to 4×
  `response_buffer_limit`.
- `HEAD` on a PHP response answers as soon as PHP sends its headers; for
  `text/event-stream`, the server signals `ClientClosed` so the script stops and
  frees its worker.
- `X-Forwarded-Port` from a trusted proxy sets `SERVER_PORT` in addition to
  `HTTP_HOST`.
- Owned child processes and their process groups terminate when the program
  returns, panics, or calls `exit` (including from a signal handler); on Linux,
  launched children also terminate when the parent is killed unless they changed
  user or gained capabilities.
- `ProcessSignalOutcome::Gone` covers a child that is no longer a child of this
  process, and group signals continue to work after the group leader exits until
  it is reaped.
- `tracing` is now an unconditional dependency of `ripht-host`.

### Fixed

- `HEAD` responses preserve declared `Content-Length` instead of sending
  `Content-Length: 0` or `502`.
- `204`, `205`, and `304` responses omit bodies (`205` sends `Content-Length: 0`)
  instead of returning `502`.
- Hop-by-hop headers from PHP (`Connection`, `Keep-Alive`, `Upgrade`, and
  similar) are dropped instead of failing the response with `502`.
- Non-ASCII / UTF-8 response header values work with `http` 1.6.
- Event streams close immediately when PHP finishes the response.
- URL paths containing `:`, `%5C`, `%3F`, `%23`, or non-UTF-8 bytes reach the
  front controller.
- `SCRIPT_NAME` preserves the configured front-controller name when the entry
  script is a symlink.
- Static file opens refuse symlinks swapped in after path resolution.
- `try_files` distinguishes files from directories (`TryFile::Path` vs
  `TryFile::Directory`).
- Completed downloads are logged as `completed` instead of `client_closed`.
- Requests whose client disconnects early receive one access log record (status
  `499` and outcome `client_closed` if no response was sent); abandoned uploads
  log as `client_closed` and only malformed request bodies log as `rejected`.
- Rejected requests (oversized bodies, trailers, malformed bodies, full queues,
  frames too large for workers) log with outcome `rejected`.
- Non-GET requests to the status route are logged and drain unread request
  bodies without breaking the connection.
- IPv4-mapped `ProxyNetwork` CIDRs normalize to their IPv4 network (and reject
  prefix lengths outside `96..=128`), repeated `X-Forwarded-For` headers join as
  one list, `X-Forwarded-For` accepts bracketed IPv6 addresses without a port,
  and malformed `X-Forwarded-Host` values return `400`.
- Managed services stop without blocking other async tasks even when Tokio's
  blocking pool is saturated, and `Service::launch` returns immediately on a
  busy or idle runtime.
- Owned process PIDs are never signaled or reaped after the process has been
  collected or replaced by a newer process with the same PID.
- On Linux, inspecting a process that exits mid-lookup reports it as gone
  instead of failing group cleanup.
- The managed-service endpoint keeps accepting connections after descriptor
  exhaustion and frees waiting slots when clients disconnect.
- The examples' run instructions name `RIPHT_PHP_SAPI_PREFIX`: every example
  links a PHP build, `echo_host` included.

### Removed

- `PhpShutdownState`, and the `shutdown` field of `PhpResponseEvent::Head`,
  `ResponseEnd` and `RequestDone`, which leaves `ResponseEnd` with no fields.
  `HostControl::snapshot` reports a shutdown's phase.
- `ExtensionPreset`. List the extensions in `ExtensionInputs::baseline`.
- `RuntimeError::{InvalidRuntimeProfile, MissingChild, NoIdleWorker,
  NoQueuedRequest, StartupCleanup}`, which nothing returned.
  `RuntimeError::Cleanup` reports a worker that could not be stopped after a
  failure.
- `WorkerPool`, `Job`, `Lease`, `CompletionAction`, and `ExitAction`.
  `HostRuntime` runs the pool, `HostRuntime::dispatch` sends it a request, and
  `HostControl::shutdown` stops it.
- `HostRuntime::subscribe_facts`, `snapshot_after`, `request_shutdown` and
  `wait_stopped`. Call them on `HostRuntime::control`.
- `PhaseDeadline`, `DeadlineError`, `TimeoutPhase::Queue` and
  `TimeoutPhase::Shutdown`. Use `Instant::checked_add` for a deadline.
- `PoolConfig::recycle_idle_after`. Use `PoolConfigBuilder::idle_timeout`.
- `ManagedServiceController::refresh_child`.
  `managed_service::Control::subscribe` reports the child's state.
- `service_endpoint::Endpoint::bind`. Use `Endpoint::reserve`, then
  `EndpointReservation::start`.
- `ProcessTopology::merge` and `ProcessTopologyError::RootMismatch`.
  `ProcessTopology::refresh_descendants` adds new descendants.
- `OwnedProcessRegistry::identity`. Use `ProcessLaunch::identity`.
- `process::capabilities::DeliveryGuard`, and `CapabilityScope::clone_sender`,
  `after_fork`, `watch`, `unwatch`, `wait` and `consume_work`. Use the
  `CapabilityRuntime` methods with the same names.
- `process::events::TokenKind::Waiter`, which no token had.
- `FilesystemEvent::with_rescan`, `WatchError::missing_path`,
  `WatchError::other`, `WatchBatcher::extend_pending` and `WatchBatcher::clear`.
  Set the event's `needs_rescan` field, and empty a batch with
  `watch::Batcher::finish`.
- `FilesystemWatcher::watch_verified`, `watch::DirectoryIdentity`,
  `watch::ContentFingerprint` and `watch::relative_watch_path`.
  `FilesystemWatcher::watch` watches a path, and a watcher from
  `FilesystemWatcher::polling` compares file contents.
- **Breaking:** `TrustedProxies::project` (now internal) and the internal width
  field from `ProxyNetworkError`.

## [0.4.0-beta.13] - 2026-12-28

### Added

- `RouterDecline::Forbidden`.

### Changed

- `ServeResolver` serves an absolute symlink that leads inside `public/`. It
  used to refuse every absolute symlink.
- The configured entry script runs wherever its file is inside `public/`.
- On Windows, a path with a colon never names a file, so it goes to the front
  controller.

### Security

- A PHP file runs whatever the letter case of its extension. `/legacy.PHP`, and
  on macOS and Windows `/index.PHP`, used to answer with the PHP source.
- A symlink is treated as the file it leads to. One to a PHP file runs, and one
  to a hidden file such as `.env` answers 403. Previously, a symlink to a PHP
  file sent its source and a symlink to `.env` sent its content.
- On Windows, a short name such as `/ENV~1` is resolved to the file it names.
  Previously, it answered with the content of `.env`.
- On Windows, the development server treats `/index.php::$DATA` as a missing
  file. Previously, it answered with the PHP source.
- The file sent is the same one that was checked, even through a path with more
  symlinks than the system follows.

### Fixed

- A folder redirect starts with exactly one `/`. Browsers read the `//docs/`
  sent for `//docs` as another website.
- A range request for an empty file answers 200 with an empty body.

## [0.4.0-beta.12] - 2026-12-27

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.11] - 2026-12-27

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.10] - 2026-12-26

### Added
- On Windows, `ConsoleClosing` reports that the console a host shares with its
  workers is closing, while the host still has time to drain.

### Fixed
- On Windows, each worker roll starts its workers with a new `RIPHT_WORKER_ROLL`
  value, so a server can give every roll its own OPcache.

## [0.4.0-beta.9] - 2026-12-26

### Added
- On Windows, worker pools and `ServerBuilder` serve PHP. Each worker runs in a
  job object, so ending it ends every process it started, and it inherits only
  the handles the host lists.
- On Windows, the `runtime-bundle` feature opens published PHP builds:
  `PhpBuild::open` reads a Windows generation, `WorkerCommand::from_php_build`
  runs its `worker.exe` with the host's `SystemRoot`, and
  `PhpBuild::php_command` runs its PHP as `worker.exe run`.

### Changed
- On Windows, `ProcessTopology::signal_all` and the other exact-signal paths
  deliver only `ProcessSignal::Kill`, through `TerminateProcess`. `Terminate`
  returns an `Unsupported` error, as `Urgent` does, instead of succeeding
  without effect.

### Fixed
- On Windows, `php_log_time` returns the ctime stamp PHP's built-in development
  server logs, as on macOS and Linux.

## [0.4.0-beta.8] - 2026-12-26

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.6] - 2026-12-21

### Added
- `ServerBuilder::write_timeout` closes a connection once a write, flush or
  shutdown on its transport stays pending that long with none completing; off
  unless set. Any completed write restarts it, the close is logged at `info`
  as `connection.write_timeout` with the peer address, and `start` refuses
  zero or a value past the clock range with `ServeError::WriteTimeout` before
  it binds. Behind an `Acceptor` the transport is the acceptor's stream. An
  HTTP/2 stream or connection held up by flow control has no write pending
  and is not detected.

### Changed
- **Breaking:** `PhpPlan::script_filename` is a `ScriptPath`: `as_path()`
  reads it, and `From<StrictPath<PublicRoot>>` builds one. `DevelopmentPlan`
  has `links_leave_root`.
- `ServeMode::DevelopmentServer` with `SymlinkPolicy::Allow` follows a link in
  the document root wherever it leads, out of the root included, as `php -S`
  does, and `ripht run -S` serves with `Allow`. Other modes and policies keep
  links inside the root, and `Deny` refuses any link in development mode too.
- Development-server mode answers 400 for a request path holding a NUL byte,
  as `php -S` does.

### Fixed
- Development-server mode with `SymlinkPolicy::Allow` serves through a
  directory linked into the document root, as `php -S` does.

## [0.4.0-beta.5] - 2026-12-20

### Added
- The host logs `worker.template_ready` (pid, epoch, `duration_ms`) when a
  worker template completes its handshake, and `worker.ready` (slot, pid,
  `duration_ms`) as each initial worker joins the pool. Replacement workers
  stay quiet.

### Changed
- A server without `held_streams` logs one `stream.grant_refused` warning
  ("held streams are off; set held_streams on the server") the first time PHP
  grants a held stream. The response is unchanged.

## [0.4.0-beta.4] - 2026-12-18

### Added
- `PhpBuild::open_in_worker` loads a generation inside a worker its host
  started, returning a `WorkerBuild` (its root and runtime profile). It checks
  the manifests, the link plan's digest and the prefix's layout without reading
  the worker and php executables or the link plan's static archives, which the
  host hashed when it built the worker command.
- A server can adopt a standard or Tokio TCP listener and run an `Acceptor`
  before HTTP. Acceptors can terminate TLS and supply HTTP/2 through ALPN.
- Host calls: `HostCalls` maps names to async handlers that receive a
  `HostCall` (the request id and the payload) and return bytes or an error
  message, and `ServerBuilder::host_calls` runs them for the workers' PHP. A
  handler runs on its own task until the call's wait or the request deadline;
  the host keeps reading the worker meanwhile and drops the handler as soon as
  PHP stops waiting.
- Held streams: with `HostRouterConfig::held_streams(HeldStreams)`, a `200`
  `text/event-stream` response with one `Ripht-Stream: <channel>` header frees
  its worker when the script ends and keeps the client connected. `StreamHub`
  (from `HostRuntime::streams`, `RunningServer::streams` and
  `PhpPool::streams`) publishes a `StreamMessage` to every stream on a channel
  and closes channels. `HeldStreams` limits streams, each stream's queue,
  message size and the hub's buffered bytes; a grant past `max_streams` is
  answered `503` with `Retry-After`. Shutdown ends every held stream, and
  `HostSnapshot` counts `held_streams` and `held_stream_refused`.
- `ServerBuilder::unbound`, `bind`, and `start_pool` configure workers for a
  caller-owned listener. `PhpPool` provides lifecycle control and
  `PhpService::fallback_for` handles unmatched HTTP paths and methods.
- `Connection` carries TCP peer and local addresses and TLS through Axum
  connect info. `ServeError::AddressRequired` reports a missing listener and
  `ServeError::RouterTransform` reports a failure composing routes.
- `PhpBuild::check_link_plan_schema` reads only a build's metadata and link
  plan, and reports a build another Ripht staged.
- `PhpBuildError::UnsupportedLinkPlanSchema { path, php_version, found }`, with
  codes `runtime_built_by_older_ripht` and `runtime_built_by_newer_ripht`.
  `PhpBuild::open` reports it before validating the rest of the build.
- `RuntimeError::WorkerStartupFailed`: the startup error a worker sent in place
  of its handshake, after the host checks its protocol and identity. Its
  message prints at most 1,024 characters of the error.
- `ProcessModel` and `PoolConfigBuilder::process_model`. `ProcessModel::Fork`
  starts one template process per distinct worker command; it starts PHP once
  and every worker forks from it, sharing its OPcache, so a replacement worker
  starts with every cached script. The template kills only a worker it forked
  and has not reaped. If the template exits, its workers end with it, are
  replaced as crashed workers, and the next fork starts a new template.
  `ProcessModel::Exec` starts each worker as its own process.
  `PoolConfigError::ForkUnsupported` refuses `Fork` off Unix.
- `PhpTraceNode::started_ns` and `PhpTrace::started_unix_ns` place a served
  trace's calls in time: each node's start is an offset from the trace's
  start, and `started_unix_ns` is the Unix time that start was read at.
  `PhpTrace::new` and `PhpTraceNode::new` build them.
- `TraceSample` and `ServerBuilder::trace_sample` choose which requests a
  traced worker records: every request (the default), one in `n`, or those a
  function of the request picks, such as a sampled `traceparent`. In a pool
  where some worker commands trace and some don't, a sampled request prefers a
  traced worker and an unsampled one an untraced worker, and either takes the
  other kind rather than wait; the trace selection goes only to traced
  workers. `HostSnapshot::trace_demoted` counts sampled requests that ran on an
  untraced worker and so recorded no trace.
- `TraceSelection::capture_types` asks traced workers for each function's
  argument and return types, delivered in `PhpTrace::types`;
  `TraceFunctionTypes`, `TraceTypeSet` and `TraceValueKind` are re-exported.
- `ServerControl::roll_workers(RollRequest)` replaces every worker with a
  new generation while the listener keeps accepting, and returns a
  `RollOutcome` once every slot is replaced, retired for memory or stopped by
  the restart policy. Idle workers stop first; a busy worker finishes its
  request, then stops. `RollRequest::max_unavailable` (default 1) caps how
  many workers are out of service at once, and while two or more workers can
  serve, one always does. Under `ProcessModel::Fork` a new template starts
  for every distinct worker command and reports ready before any worker
  stops, so replacements read `PHPRC`, the php.ini scan directory and preload
  afresh with an empty OPcache; the template it replaces exits after its last
  worker. A roll requested during another replaces the first one's workers
  too, and both return when it completes. `RollError` reports a host that is
  not running, a replacement or template that failed to start (no further
  worker stops), templates lost twice during the roll, and a closed
  supervisor.
- `RuntimeError::WorkerTemplateLost`: a worker template exited while its
  workers served.

### Changed
- Plain TCP listeners accept HTTP/2 with prior knowledge as well as HTTP/1.1.
- `ServerBuilder::router_transform` runs before bind and worker startup. Its
  PHP fallback becomes available when the worker pool starts.
- **Breaking:** `PhpTrace` and `PhpTraceNode` are `#[non_exhaustive]`; build
  them with `PhpTrace::new` and `PhpTraceNode::new`.
- **Breaking:** `PoolConfig` defaults to `ProcessModel::Fork` on Unix and
  `ProcessModel::Exec` on Windows. A worker that implements the protocol
  itself, rather than through `ripht_php_worker::PhpWorker`, needs `Exec` or
  the template frames.

### Removed
- **Breaking:** `PhpBuildError::UnexpectedLinkPlanSource`. A build is no longer
  checked for a coroutine context, whatever its extensions.

### Fixed
- A forced or cancelling shutdown no longer hangs when a request finishes
  at the moment shutdown starts. The pool now accepts that request's
  completion and stops its worker.

## [0.4.0-beta.3] - 2026-12-13

First release of `ripht-host`, the PHP-first HTTP host and worker-pool
runtime.

- Static file serving under a capability-held public root: byte ranges,
  conditional requests, and precompressed (`br`/`gzip`/`zstd`) selection.
- `ServeResolver` request-to-plan policy: front-controller and script-file
  modes, try-files, directory indexes, hidden-file and symlink policies.
- Framed worker transport: the host validates each worker's handshake and the
  order of its response frames. The frame types belong to the internal
  `ripht-php-protocol` crate and are not part of this crate's API.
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
  and lists in the three single-value headers.
- `HostRouterConfig::with_status_body`: a host whose status shape is part of
  its own product contract renders the document while the engine keeps the
  route — the request id, the access observation, and answering without an
  admission permit so status still reports while the pool is saturated.
- A runtime generation is validated by its contents, not by the tool that
  produced it, so any structurally valid generation is accepted. Workers are
  spawned with the `RIPHT_WORKER` environment token.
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
  with axum's message. Failures return `ServeError::RouteMount`. Under
  `panic = "abort"` the dry-run cannot convert the panic and the process aborts.
- Worker protocol v8: the host speaks `worker-v8` and refuses a worker whose
  handshake reports another protocol version. `WorkerReady` carries an opaque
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
  lease. A lease failure is `RuntimeBundleError::Lease`.
- Typed extension records. The runtime profile records the extensions the
  provider compiled into the static runtime as `BuiltExtension` values: a
  `PhpExtensionName`, an `ExtensionOrigin` (`Builtin` when the extension is
  compiled from the PHP source tree, `ThirdParty` when it has its own
  digest-pinned `ExtensionArtifact`), why it is present (`ExtensionSource`,
  with a `Dependency` variant for an extension only another one needs), and a
  version. Exported: `PhpExtensionName`, `PhpExtensionNameError`,
  `BuiltExtension`, `BuiltExtensions`, `ExtensionOrigin`, and
  `ExtensionArtifact`. `PhpExtensionName` is the one validated spelling of an
  extension name. It implements `Borrow<str>`, so a
  `BTreeSet<PhpExtensionName>` answers `contains("swoole")`.
- `RuntimeProfileMetadata::extensions()` returns `&BuiltExtensions`, and
  `ResolvedExtension::name()` returns `&PhpExtensionName`.
- `RUNTIME_PROFILE_METADATA_SCHEMA_VERSION` is 5 and the build lock schema,
  `RESOLVED_BUILD_LOCK_SCHEMA_VERSION` in `ripht-build`, is 4. A profile or lock
  of another schema version is refused with `UnsupportedSchemaVersion`.

The published crate does not execute PHP by itself; the PHP bridge lives in
the `ripht-php-worker` companion crate. The public API is beta and may change
before a stable release.
