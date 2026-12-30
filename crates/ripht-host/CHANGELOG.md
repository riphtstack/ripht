# Changelog

## [0.4.0-beta.15] - 2026-12-30

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.14] - 2026-12-29

### Breaking changes

- Worker protocol 12: host and worker need the same protocol version, and the
  worker refuses a host with another one.
- The host replaces every worker that ends. One that crashes during a request is
  replaced at once. One that cannot start, or ends before it takes a request, is
  started again at once, then after 100 ms, doubling up to 10 seconds until a
  worker takes a request. `RestartPolicy`, `PoolConfig::restart`,
  `PoolConfigBuilder::restart`, `RollOutcome::stopped_by_policy` and
  `RollOutcome::retired` are gone.
- A PHP page that is not an event stream runs to its end when its client leaves,
  also after `fastcgi_finish_request()`, and its worker stays. It keeps that
  worker busy until it ends or reaches the request timeout.
- `ServerBuilder::write_timeout` is 60 seconds unless set. It also closes an
  HTTP/2 connection once every open stream waits for a client that takes no more
  bytes.
- `ServerBuilder` has a fourth type parameter, `ServerListener` once it has an
  address or a listener. `start`, `acceptor`, `write_timeout`,
  `connection_idle_timeout` and `max_connections` need one, and `start_pool` is
  for a builder without. `ServeError::AddressRequired` is gone.
- `serve_router` returns nothing: it serves until its shutdown future completes.
- `ResolverConfig::try_files` is a `Vec<TryFile>`: `Path`, `Directory` or
  `FrontController`, which tell files from directories. `"/index.php"` and
  `ResolverBuildError::UnsupportedTryFile` are gone.
- `RuntimeAdapter::Payload` needs `FrameBytes`.
- `PhpResponseEvent::Head` holds header values as bytes
  (`Vec<(String, Vec<u8>)>`). The `shutdown` field of `Head`, `ResponseEnd` and
  `RequestDone` is gone, which leaves `ResponseEnd` with no fields, and so is
  `PhpShutdownState`. `HostControl::snapshot` reports a shutdown's phase.
- `HostFact::WorkerExited::reason` is an `Option<WorkerStopReason>`; `None` is a
  worker that ended by itself.
- `HostCalls::register` returns `Result<(), HostCallNameError>` and refuses
  names PHP cannot call.
- `ProcessTopology::signal_all` returns the `Vec<ProcessSignalError>` of the
  processes it could not signal.
- `ProcessRegistryError::{Capture, Wait, GroupSignal, Cleanup}` have the fields
  `program`, `pid` or `identity`, and `source`, and their text names the program
  and process ID.
- The text of an error holds its cause, and `source()` returns only a cause the
  text leaves out. A program that prints the whole chain prints each cause once.
- The codes of `MountPrefixError` and `RouteMountError` have underscores instead
  of dots, such as `mount_prefix_no_segment`. The codes of `PhpBuildError` begin
  with `build_` instead of `runtime_`, such as `build_changed`, and
  `runtime_built_by_older_ripht` and `runtime_built_by_newer_ripht` are
  `build_from_older_ripht` and `build_from_newer_ripht`.
- In log events and serialized facts, `slot` is `slot_id`,
  `selection_generation` is `trace_revision`, `request_trace` is
  `request_traced`, the `exit` of a worker is `reason`, and `cancelling` and
  `cancelled` are `canceling` and `canceled`. The `worker.memory_recycle` event
  is gone: `worker.exited` gives the reason.
- Managed-service endpoint protocol 3. `generation` is `run_id` and
  `wrong_generation` is `wrong_run_id` in its messages.
  `RIPHT_MANAGED_SERVICE_ADDR` is `RIPHT_MANAGED_SERVICE_ADDRESS`, and
  `RIPHT_MANAGED_SERVICE_GENERATION` is `RIPHT_MANAGED_SERVICE_RUN_ID`.
  `Client::request_stop` takes a `managed_service::Stop`, and
  `ClientError::Remote` holds the public `service_endpoint::ErrorCode`.
- Cargo feature `runtime-bundle` is `php-build`.
- The items of [`ripht-build`](../ripht-build/CHANGELOG.md),
  [`ripht-runtime-manifest`](../ripht-runtime-manifest/CHANGELOG.md) and
  [`ripht-php-protocol`](../ripht-php-protocol/CHANGELOG.md) that this crate
  exports, such as `ConnectionMetadata`, have the new names of those crates.

#### Renamed or replaced

| Old | New |
| --- | --- |
| `ServerControl` | `HostControl` |
| `ServerControl::set_trace_selection` | `HostControl::set_trace_patterns` |
| `HostRuntime::set_trace_selection` | `HostRuntime::set_trace_patterns` |
| `ServerBuilder::trace_selection` | `ServerBuilder::trace_patterns` |
| `TraceSelection` | `TracePatterns`, built with `new`, `include`, `exclude` and `capture_types`, or `from_lists` |
| `HostRuntime::subscribe_facts` | `HostControl::subscribe_facts` |
| `HostRuntime::snapshot_after` | `HostControl::snapshot_after` |
| `HostRuntime::request_shutdown` | `HostControl::shutdown` |
| `HostRuntime::wait_stopped`, `ServerControl::wait_stopped` | `HostControl::wait` |
| `ControlSnapshot` | `ShutdownSnapshot` |
| `ControlSnapshot::generation` | `ShutdownSnapshot::revision` |
| `ControlError` | `ShutdownError` |
| `ControlError::GenerationExhausted` | `ShutdownError::RevisionExhausted` |
| `HostSnapshotState` | `ShutdownPhase` |
| `HostSnapshotState::Terminal` | `ShutdownPhase::Stopped` |
| `HostSnapshot::state` | `HostSnapshot::phase` |
| `ShutdownPhase::Cancelling` | `ShutdownPhase::Canceling` |
| `RequestOutcome::Cancelled` | `RequestOutcome::Canceled` |
| `HostFact::RequestTrace` | `HostFact::RequestTraced` |
| `HostFact::WorkerExited::exit` | `HostFact::WorkerExited::reason` |
| `WorkerExit` | `WorkerStopReason` |
| `WorkerExit::Clean`, `WorkerExit::Crash` | `reason: None` in `HostFact::WorkerExited` |
| `WorkerExit::Recycle`, `WorkerExit::Retired` | the exact reason, such as `WorkerStopReason::MaxRequests` or `WorkerStopReason::Shutdown` |
| `PhpExecutionReport::php_success` | `PhpExecutionReport::succeeded` |
| `RuntimeError::RequestCancelled` | `RuntimeError::RequestCanceled` |
| `RuntimeError::Control` | `RuntimeError::Shutdown` |
| `RuntimeError::TraceSelectionGenerationExhausted` | `RuntimeError::TraceRevisionExhausted` |
| `RuntimeError::TraceSelectionDelivery` | `RuntimeError::TraceDelivery` |
| `RuntimeError::TraceSelectionDelivery::generation` | `RuntimeError::TraceDelivery::revision` |
| `PoolConfig::recycle_idle_after` | `PoolConfigBuilder::idle_timeout` |
| `PoolConfigError::InvalidIdleTimeout` | `PoolConfigError::IdleTimeoutRequired` |
| `ResolverConfig::entry` | `ResolverConfig::front_controller` |
| `ResolverConfig::router` | `ResolverConfig::router_script` |
| `ResolverBuildError::EntryEscapesPublicRoot` | `ResolverBuildError::FrontControllerEscapesPublicRoot` |
| `ResolverBuildError::EntryInvalid` | `ResolverBuildError::FrontControllerInvalid` |
| `ResolverBuildError::EntryNotAFile` | `ResolverBuildError::FrontControllerNotAFile` |
| `ResolverBuildError::EntryNotPhp` | `ResolverBuildError::FrontControllerNotPhp` |
| `ResolverBuildError::EntryOutsidePublicRoot` | `ResolverBuildError::FrontControllerOutsidePublicRoot` |
| field `entry` of these five errors | `front_controller` |
| `ResolverBuildError::RouterNotAFile` | `ResolverBuildError::RouterScriptNotAFile` |
| `ResolverBuildError::RouterNotAFile::router` | `ResolverBuildError::RouterScriptNotAFile::router_script` |
| `RouterPlan::then_script` | `RouterPlan::runs_script_on_decline` |
| `HostRouterConfig::status_route` | `HostRouterConfig::with_status_path` |
| `Connection::tls` | `Connection::is_tls` |
| `HostCalls::handler` | `HostCalls::register` |
| `HeldStreamsError::Queue` | `HeldStreamsError::QueueTooLarge` |
| `ProxyNetworkError::addr` | `ProxyNetworkError::address` |
| `PhpBuild::check_link_plan_schema` | `PhpBuild::ensure_link_plan_schema` |
| `PhpBuildError::LicenseBundle` | `PhpBuildError::LicenseNotices` |
| `child_output::Cancel` | `child_output::CancelSignal` |
| `child_output::Woken` | `child_output::OutputWait` |
| `child_output::Woken::Cancelled` | `child_output::OutputWait::Canceled` |
| `ProcessOutputBatch::known` | `ProcessOutputBatch::is_known` |
| `ProcessOutputBatch::captured` | `ProcessOutputBatch::is_captured` |
| `ProcessOutputBatch::more` | `ProcessOutputBatch::has_more` |
| `FailureCredentials::generation` | `FailureCredentials::run_id` |
| `CapabilityError::receiver_consumed` | `CapabilityError::is_receiver_consumed` |
| `ProcessTopology::capture_descendants` | `ProcessTopology::capture`, with an empty set |
| `ProcessTopology::merge` | `ProcessTopology::refresh_descendants` |
| `OwnedProcessRegistry::identity` | `ProcessLaunch::identity` |
| `CapabilityScope::after_fork`, `clone_sender`, `consume_work`, `unwatch`, `wait`, `watch` | the same methods of `CapabilityRuntime` |
| `managed_service::ManagedService` | `managed_service::Service` |
| `ManagedService::controller` | `Service::control` |
| `managed_service::ManagedServiceController` | `managed_service::Control` |
| `ManagedServiceController::generation` | `Control::run_id` |
| `ManagedServiceStatus::generation` | `Status::run_id` |
| `managed_service::ManagedServiceControlError` | `managed_service::ControlError` |
| every other `managed_service::ManagedService…` | the name without `ManagedService`, such as `managed_service::Config` |
| `service_endpoint::ENDPOINT_GENERATION_ENV` | `service_endpoint::ENDPOINT_RUN_ID_ENV` |
| `service_endpoint::Credentials::generation` | `service_endpoint::Credentials::run_id` |
| `service_endpoint::Snapshot::generation` | `service_endpoint::Snapshot::run_id` |
| `service_endpoint::EndpointError::GenerationMismatch` | `service_endpoint::EndpointError::RunIdMismatch` |
| `EndpointError::GenerationMismatch::controller` | `EndpointError::RunIdMismatch::control` |
| `service_endpoint::Endpoint::bind` | `Endpoint::reserve`, then `EndpointReservation::start` |
| `watch::FilesystemKind` | `watch::FilesystemEventKind` |
| `watch::FilesystemEvent::rescan` | `watch::FilesystemEvent::needs_rescan` |
| `watch::FilesystemWatcher::recommended` | `watch::FilesystemWatcher::native` |
| `watch::FilesystemWatcher::watch_verified` | `watch::FilesystemWatcher::watch` |
| `watch::WatchError` | `watch::Error` |
| `watch::WatchMode` | `watch::Mode` |
| `watch::WatchChangeKind` | `watch::ChangeKind` |
| `watch::WatchChange` | `watch::Change` |
| `watch::WatchBatch` | `watch::Batch` |
| `watch::WatchBatch::events` | `watch::Batch::changes` |
| `watch::WatchBatch::rescan` | `watch::Batch::needs_rescan` |
| `watch::WatchBatcher` | `watch::Batcher` |

#### Removed

- `WorkerPool`, `Job`, `Lease`, `CompletionAction` and `ExitAction`.
  `HostRuntime` runs the pool, `HostRuntime::dispatch` sends it a request, and
  `HostControl::shutdown` stops it.
- The former `HostControl`, a pool state machine, with `running`, `advance` and
  `mark_stopped`. A `HostControl` comes from `HostRuntime::control`, and the
  runtime moves its phases.
- `PhaseDeadline`, `DeadlineError`, `TimeoutPhase::Queue` and
  `TimeoutPhase::Shutdown`. Use `Instant::checked_add` for a deadline.
- `ServeError::Listener` and `RuntimeError::{Serve, ResponseReceiverClosed,
  ControlReceiverClosed}`.
- `RuntimeError::{InvalidRuntimeProfile, MissingChild, NoIdleWorker,
  NoQueuedRequest, StartupCleanup}`. `RuntimeError::Cleanup` reports a worker
  that could not be stopped after a failure.
- `ManagedServiceController::refresh_child`.
  `managed_service::Control::subscribe` reports the child's state.
- `ProcessTopologyError::RootMismatch`, `process::capabilities::DeliveryGuard`
  and `process::events::TokenKind::Waiter`.
- `FilesystemEvent::with_rescan`, `WatchError::missing_path`,
  `WatchError::other`, `WatchBatcher::extend_pending` and `WatchBatcher::clear`.
  Set the event's `needs_rescan` field, and empty a batch with
  `watch::Batcher::finish`.
- `watch::DirectoryIdentity`, `watch::ContentFingerprint` and
  `watch::relative_watch_path`. A watcher from `FilesystemWatcher::polling`
  compares file contents.
- `FactSubscriber::blocking_receive`, `PhpTrace::with_types` and
  `ProcessLaunch::captured`. Await `FactSubscriber::receive`, and set the public
  field `PhpTrace::types`.
- `TrustedProxies::project` and the width field of `ProxyNetworkError`.
- `ExtensionPreset`. List the extensions in `ExtensionInputs::baseline`.

### Added

- Each PHP error and `error_log()` line of a request is a log event on
  `ripht::php` (`php.message`, with `request_id` and `path`).
  `RuntimeAdapter::reports_messages` turns this off for an adapter that reports
  them itself.
- `HostRouterConfig::request_body_limit`, `request_body_budget` and
  `request_body_timeout`. A body over the limit gets `413`. All bodies together
  stay under the budget, four times the limit unless set; one that needs more
  gets `503` with `Retry-After: 5`. A client that sends nothing for 60 seconds
  gets `408`, and so does a very slow one once others are refused for lack of
  budget.
- `MAX_BODY_BYTES` (128 MiB), the most `request_body_limit` and
  `response_buffer_limit` take. A server with a larger one does not start
  (`ServeError::RequestBodyLimit`, `ServeError::ResponseBufferLimit`), nor does
  one with a body timeout of zero (`ServeError::RequestBodyTimeout`).
- `HostRouterConfig::trusted_proxies`. `X-Forwarded-Port` from a trusted proxy
  sets `SERVER_PORT`, and `HTTP_HOST` unless it is the scheme's default port.
- `ServerBuilder::connection_idle_timeout` closes a connection that has no open
  request, after 75 seconds unless set. A connection that has not finished its
  TLS handshake closes after 10 seconds.
  `ServeError::ConnectionIdleTimeout` refuses a duration the server cannot use.
- `PoolConfig::with_request_timeout` returns the settings with another request
  timeout.
- `ServerBuilder::max_connections` limits open connections, 1,024 plus one for
  each held stream the server allows unless set. When all are taken, the one
  idle longest closes to make room; if none is idle, new ones wait in the
  system's queue.
- Log events on `ripht::server`: `connection.limit_reached`,
  `connection.limit_lowered`, `connection.accept_failed`, `response.refused`
  (with `request_id`) for a PHP response that cannot be sent, and
  `response.header_dropped` (debug, field `header`).
- `WorkerStopReason`, the reason the host stopped a worker. The `worker.exited`
  log event has it as `reason` for every worker that ends, and
  `worker.start_failed` reports a worker that did not start. Both have
  `retry_in_ms` when the next start waits.
- `WorkerState::Retrying` (`"retrying"`) for a worker whose start is tried
  again, and `WorkerStatus::children_ready_at_start`, the PHP children it had
  ready when it first filled its pool.
- `RuntimeError::WorkerNotStarted` names the worker program and a missing
  directory, and `RuntimeError::WorkerExitedBeforeReady` the exit status.
- `RollError::PublicRoot`.
- `RequestOutcome::RequestBodyBudgetExhausted`
  (`"request_body_budget_exhausted"`).
- `PhpExecutionReport::messages_left_out`.
- `LaunchError::RuntimeStopped` when launching a managed service on a stopped
  Tokio runtime.
- `HostCallNameError`, with `reason()`.
- Log event `service.accept_failed` (fields `run_id`, `error`) on
  `ripht::service`, and warning `worker.process_left_running` (fields `pid`,
  `process_pid`) on `ripht::worker` for each process a worker started that could
  not be ended.
- Static serving allows files under top-level `/.well-known/` while still
  blocking hidden entries inside it.

### Changed

- The request timeout starts after the request body has arrived, and a body is
  read before its request takes a worker or a place in the queue.
- `HostRouterConfig::response_buffer_budget` is four times
  `response_buffer_limit` unless set, and a budget below the limit counts as the
  limit.
- `PhpExecutionReport::messages` holds a request's first 500 and last 500
  messages, up to 16 KiB of each. `php.messages_left_out` logs how many are
  missing.
- When every address in `X-Forwarded-For` is trusted, `REMOTE_ADDR` is the
  leftmost.
- A roll starts missing workers and reads the links of the public directory
  again, so new workers serve the release a link names. A roll that fails keeps
  the current release until the next one, unless a new worker was already ready.
- A worker memory limit also covers forked workers. A worker over it finishes
  its request and is replaced every time.
- Soft limits on open files are raised to 3 per connection and 256 more, up to
  the hard limit. Workers keep the original limit.
- A graceful stop does not wait for WebSockets, and gives an event stream one
  second to end by itself. `ShutdownOutcome` reports the reason and deadlines of
  the stop itself.
- `CONNECT` to PHP or a file returns `405`.
- `HEAD` on an event stream returns as soon as PHP has sent the headers, and the
  script stops as if its client had left.
- `RuntimeError::StopFailures` and `RuntimeError::SpawnCleanup` name each
  reason, and `StopFailures` the slot of each worker that could not be stopped.
- Errors about the public root, the front controller and the router script name
  no `[serve]` setting. A public root is refused with "it does not exist" or "it
  is not a directory".
- Child processes that `OwnedProcessRegistry` started end with their process
  groups when the program returns, panics or calls `exit`. On Linux they also
  end when the parent is killed, unless they changed user or gained
  capabilities.
- `ProcessSignalOutcome::Gone` covers a child that is no longer a child of this
  process, and group signals continue to work after the group leader exits until
  it is reaped.
- On Windows, `WorkerCommand::new` keeps `SystemRoot` in the worker's
  environment, which PHP's curl extension needs.

### Fixed

- **On Windows, stopping or replacing a worker could end programs that Ripht did
  not start.** Windows gives the process ID of a program that has ended to a new
  one. A worker's job object now ends what that worker started and nothing else.
  On every system a process is identified by its ID and start time, so a program
  that got the ID of an ended child or parent is never signaled, reaped or
  counted as a child. If you run Ripht on Windows, upgrade.
- A graceful stop finishes the requests that began: queued ones even with one
  worker, uploads, downloads, the end of a large HTTP/2 response and a first
  request that was half sent.
- A server stopped right after it starts to listen stops as asked. It could end
  with `ServeError::ListenerStopped`.
- A forced stop ends a worker that is still starting.
- When the server's request timeout ends a request, the client gets `504`. It
  could get `502`.
- A roll ends with `RollError::ReplacementFailed` when a new worker ends before
  its first request. It could go on without end.
- A PHP request whose client left before the response has its report in
  `RequestCompletion::php`, and its call tree if it was traced.
- A static file dated before 1970 or after 9999 is sent, without `ETag` and
  `Last-Modified`. The connection closed without a response.
- A request body in a transfer coding other than `chunked`, such as
  `Transfer-Encoding: gzip, chunked`, is refused with `501`. PHP got it still
  compressed and could not tell.
- Uploads up to `request_body_limit` reach PHP whatever bytes they hold.
- A process that forks workers and does not respond for 2 seconds is killed and
  replaced.
- A PHP response with more distinct header names than the server can send
  returns `502`.
- `HEAD` responses keep a declared `Content-Length` instead of sending
  `Content-Length: 0` or `502`, and `204`, `205` and `304` responses leave out
  the body (`205` sends `Content-Length: 0`) instead of returning `502`.
- Hop-by-hop headers from PHP (`Connection`, `Keep-Alive`, `Upgrade` and
  similar) are dropped instead of failing the response with `502`.
- Non-ASCII response header values work.
- An event stream closes as soon as PHP finishes the response.
- URL paths containing `:`, `%5C`, `%3F`, `%23` or bytes that are not UTF-8
  reach the front controller, and `SCRIPT_NAME` keeps the configured
  front-controller name when that script is a symlink.
- Static file opens refuse symlinks swapped in after path resolution.
- Outcomes in the request log:
  - `completed` for a finished download, which was `client_closed`.
  - `client_closed` with status `499` for a client that leaves before the
    response, also during an upload. A client that closes its connection right
    after sending may leave no record.
  - `rejected` for an oversized or malformed body, trailers, a full queue, a
    held stream refused with `503` and a frame too large for a worker.
  - `server_error` for a static file that gets shorter or cannot be read during
    its download.
  - `canceled` for a request the server ended.
- A request to the status route that is not a `GET` is logged, and its unread
  body does not break the connection.
- A `ProxyNetwork` of IPv4-mapped addresses is its IPv4 network, and a prefix
  length outside `96..=128` is refused. Repeated `X-Forwarded-For` headers join
  as one list, which may hold bracketed IPv6 addresses without a port. A
  malformed `X-Forwarded-Host` returns `400`.
- Managed services stop without blocking other async tasks, even when Tokio's
  blocking pool is full, and `Service::launch` returns at once.
- The managed-service endpoint keeps accepting connections after the process ran
  out of file descriptors, and frees a waiting place when its client leaves.
- On Windows, `FilesystemWatcher::watch` names a missing path, and errors show a
  path as `C:\app` instead of `\\?\C:\app`.
- On macOS, a process that cannot be read does not keep the rest of its tree
  from being stopped. On Linux, one that ends while it is looked up counts as
  gone.
- On macOS, a child can be reaped as soon as `ProcessEvent::ProcessExited`
  arrives. A few times in ten thousand, `OwnedProcessRegistry::poll` still
  returned `ProcessWait::Running` then, and no second event followed.
- On macOS, a child stopped with `SIGSTOP` stays alive and can continue.
  `OwnedProcessRegistry::poll` and managed services took it for ended and killed
  it.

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
