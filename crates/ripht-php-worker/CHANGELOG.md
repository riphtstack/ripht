# Changelog

## [0.4.0-beta.15] - 2026-12-29

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.14] - 2026-12-29

### Breaking changes

- Protocol 12: `WORKER_TOKEN` is `worker-v12`, and host and worker need the same
  protocol version. `is_worker_process` returns `true` for a host of any
  version, and `PhpWorker::serve` then refuses another version and names both.
- `PhpWorker::on_ready` passes a `WorkerReporter` to the hook.
- `execution_context` takes the `PhpRequestFrame` by value.
- `TraceUpdate`, which was `TraceSelection`, has `revision` and `patterns`, a
  `TracePatterns`.
- `WorkerInputError` does not convert from `io::Error`. Use
  `WorkerInputError::ReaderStart`.
- The text of an error holds its cause, and `source()` returns only a cause the
  text leaves out.

#### Renamed or replaced

| Old | New |
| --- | --- |
| `HostCallOutcome` | `HostOutcome` |
| `HostRequestWriter` | `HostWriter` |
| `WorkerResponseSession::host_request_writer` | `WorkerResponseSession::host_writer` |
| `trace_observer_requested` | `is_trace_observer_requested` |
| `WorkerError::AfterRequest` | `WorkerError::AfterRequestPanic` |
| `TraceSelection` | `TraceUpdate` |
| `TraceSelection::generation` | `TraceUpdate::revision` |
| `WorkerInput::take_trace_selection` | `WorkerInput::take_trace_update` |

#### Removed

- `PhpWorker::shutdown_relay_source`,
  `WorkerResponseSession::with_shutdown_relay_source`, `ShutdownRelay`, and
  `WorkerResponseError::ShutdownRelaySource` and `ShutdownRelaySourceAfterSink`.
  To stop the host from a worker, call `HostPort::request` with
  `HostRequestKind::Drain`.
- `RequestMapError::NonTextHeader`, `RequestMapError::InvalidContentType`,
  `WorkerResponseError::UnsupportedAbortReason` and
  `WorkerResponseSink::is_finished`.

### Added

- `WorkerReporter::children_ready` tells the host how many PHP children a worker
  started ahead of requests.
- `defer_shutdown_to` leaves Ctrl-C, `SIGTERM`, Ctrl-Break and a closing console
  to the host process, and `shutdown_host` returns that process's id. A process
  that works for a request calls `defer_shutdown_to` with it.
  `WorkerError::ShutdownSignals` reports handlers that could not be installed.

### Changed

- With `PhpWorker::drain_on_signal`, a worker leaves `SIGHUP` to its host too,
  unless it starts with `SIGHUP` ignored, as under `nohup`.
- A worker sends a response body in frames of up to 64 KiB.

### Fixed

- Header bytes reach PHP unchanged, and a `Connection` header that ends with a
  comma, such as `Connection: close,`, is accepted.
- A worker logs why it refused a request with `400`.
- A process that a worker's PHP script starts with `pcntl_fork` ends on `SIGINT`
  and `SIGTERM` once the process that forked it has ended. What it prints is
  left out of the response, and the worker's next request no longer fails with a
  `502` after it exits.

## [0.4.0-beta.13] - 2026-12-28

### Changed

- `PhpWorker` runs a script whose `.php` extension has any letter case.

## [0.4.0-beta.12] - 2026-12-27

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.11] - 2026-12-27

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.10] - 2026-12-26

### Changed
- On Windows, `PhpWorker::drain_on_signal` also leaves a closing console to a
  host that listens for it, so the request in flight can finish.

## [0.4.0-beta.9] - 2026-12-26

### Added
- On Windows, a worker reads request frames and writes response frames over
  the two named pipes its host names in `RIPHT_WORKER_CHANNEL`, and request
  paths reach PHP without the `\\?\` prefix.
- On Windows, `PhpWorker::drain_on_signal` leaves Ctrl-C and Ctrl-Break to the
  host, so the request in flight finishes while the host drains.

## [0.4.0-beta.8] - 2026-12-26

### Added
- `PhpWorker::on_ready` runs a callback once in each serving worker, after its
  ready handshake and before its first request.

### Fixed
- The worker's request reader and its template lifeline block every signal
  except the synchronous faults, so PHP receives the signals a request blocks on
  its own thread.

## [0.4.0-beta.6] - 2026-12-21

### Changed
- `execution_context` accepts a development-server frame with
  `links_leave_root` when its script path lies under the document root as
  written, with no `.` or `..` component, and the target is a regular `.php`
  file; every other frame keeps the canonical containment check.
  `RequestMapError::ScriptOutsideDocumentRoot::script` then holds the
  requested path.

## [0.4.0-beta.5] - 2026-12-20

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.4] - 2026-12-18

### Added
- `HostPort::call` runs a named host handler on a payload and blocks until the
  host answers with a `HostCallResult`, under the bounds `HostPort::request`
  has. It shares the request's one outstanding call and its call ids; a reply
  completes the waiting call only when its request, worker generation, call id
  and kind all match. `HostCallOutcome` takes the answer type as a parameter,
  `HostDecision` by default.
- `PhpWorker::serve` runs as its pool's template when the host starts it as
  one: it starts PHP once through the bootstrap, then forks a worker for each
  fork the host sends, and refuses a fork while the process runs a second
  thread. A forked worker keeps descriptors 0 to 2, its two streams, what PHP
  opened while it started and the read end of the template's lifeline, and
  ends itself when the template exits.
- `WorkerError::Template`: the template could not read the host's commands or
  report to it.
- A request the host left out of its trace sample runs without a trace
  session, and a traced request's `Trace` frame carries each call's start
  offset and the trace's Unix start time.
- A selection that captures types arms type capture, and the `Trace` frame
  carries the profile.

### Changed
- **Breaking:** worker protocol version 11. A bootstrap that fails sends
  `WorkerStartupFailed` with its error before `PhpWorker::serve` returns it.

## [0.4.0-beta.3] - 2026-12-13

Initial release of `ripht-php-worker`, the private bridge between a host and
the PHP worker processes it spawns. The crate re-exports the framed wire
protocol from `ripht-php-protocol` and owns request-frame validation, projection
into a SAPI request, response sinks, and the worker loop itself.

- Protocol: `WorkerInputFrame` and `WorkerResponseFrame`, the versioned
  handshake, and `PhpRequestFrame`. The version is checked on both sides — a
  worker refuses a mismatched init frame before announcing itself ready, so a
  host and a worker from different builds fail at the handshake rather than
  somewhere later in a request.
- `PhpWorker`: the worker loop. It owns the ordering rules the protocol
  depends on — the engine is initialized *before* the ready
  frame rather than after, the frame reader is spawned before the worker
  announces itself, a response sink is taken exactly once, and a completion
  report follows its terminal frame. Consumers supply only what the engine
  cannot know: how to start PHP, what the build is, what the shutdown plane
  currently says, and the response buffer limit that must agree with the host's.
- The stdout discipline the protocol requires is enforced at the descriptor
  boundary: inherited fd 1 is preserved for private response frames, then the
  host-provided fd 3 becomes application stdout and is closed before PHP boots.
  Application stderr remains on fd 2, so hosts receive both streams without
  exposing response framing.
- A request that cannot be mapped is answered, not fatal. A malformed request
  frame becomes a 400 or 500 with a plain-text body and a completion report,
  and the worker stays available.
- Host-selected function tracing is applied per request. An empty selection
  clears the patterns rather than arming an empty include set, and a refused
  selection leaves the previous one in force and the worker serving — the
  selection is host input, and one bad pattern is not grounds to lose a worker.
- Response sinks are single-threaded by construction: `ResponseSink` carries no
  `Send` bound and a sink never leaves the call it was moved into, so per-frame
  writes are serialized by the session rather than by a shared lock.
- Protocol v8: `PROTOCOL_VERSION` is 8 and `WORKER_TOKEN` is `worker-v8`, so a
  host and a worker on different protocol versions refuse each other at the
  environment. `WorkerResponseFrame::HostRequest` (worker to host) and
  `WorkerInputFrame::HostReply` (host to worker) carry the typed vocabulary
  `HostRequestKind`, `HostDecision`, `HostStatusFacts`, and the closed reason
  enums `HostDeferral` and `HostRefusal`. Each frame has its own size limit
  (`HOST_REQUEST_FRAME_LIMIT`, `HOST_REPLY_FRAME_LIMIT`), and `call_id` stays
  within 48 bits (`MAX_HOST_CALL_ID`) so it survives a PHP JSON round trip.
- `WorkerReady` carries `extensions`, an opaque fingerprint of the engine
  extensions linked into the worker. `PhpWorker::extension_fingerprint` sets it;
  the default, an empty string, means none. A handshake without the field
  decodes as empty, so a worker on another protocol version is refused by
  `WorkerReady::validate` with `ProtocolError::Version`.
- `ProtocolError::UnsupportedFrame` names a well-formed frame kind the receiving
  side does not implement. `ProtocolError::FieldTooLong` reports a handshake
  field over its limit: `WorkerReady::validate` refuses an `extensions`
  fingerprint longer than `MAX_EXTENSION_FINGERPRINT_LEN` (4096 bytes).
  `ProtocolError::HostCallId` reports a host request whose call id is `0` or
  above `MAX_HOST_CALL_ID`. `encode_frame_with_limit` encodes a frame body
  against an explicit limit.
- `HostPort`: the request-scoped port a native uses to ask the host for
  something. `HostPort::request(kind, timeout)` writes one `HostRequest` frame,
  blocks the calling thread until the host's `HostReply` arrives, and returns a
  `HostCallOutcome`: `Reply(HostDecision)`, `TimedOut`, `HostAbort`,
  `ClientClosed`, `DeadlineExceeded`, `Shutdown`, `WriteFailed`, `Busy`, or
  `Unavailable`. Each has a stable `code()`. The wait ends with the first of
  these, highest precedence first: a reply that has arrived, the request having
  ended, the host's stream having closed, the request deadline, a client close,
  a host abort, the timeout. A call that is already over when made (zero
  timeout, an earlier control signal, a closed stream) writes nothing and
  reports why at once.
- The wait sleeps on a condition variable and never polls. The input reader
  notifies it after applying each `Control` frame, and closes it on end of input
  and on reader failure or panic, so a blocked native learns of an abort,
  deadline, or shutdown in the time a thread takes to wake. `timeout` is honored
  exactly, up to `MAX_HOST_CALL_TIMEOUT` (60 s); `DEFAULT_HOST_CALL_TIMEOUT`
  (5 s) is longer than the host's one-second answer bound.
- One call is pending per request: a second concurrent call returns `Busy` and
  is never queued. Call ids count up from 1 within a request and stay within
  `MAX_HOST_CALL_ID`; a reply for any other call id, for a completed or
  different request, or for another worker generation is dropped without
  failing the reader.
- The request frame is encoded into one buffer and written with one `write_all`
  under the response session's writer lock, so it falls between two response
  frames and never inside one, and it is written before `RequestDone`, never
  after. A failed write returns `WriteFailed` and fails the response session, as
  a failed response write does: the sink stops writing and the request's
  completion reports the error.
  `WorkerResponseSession::host_request_writer` hands out the writer, and
  `WorkerExecution::with_host_writer` attaches it; `PhpWorker::serve` does both,
  and `into_payload_and_options` then carries the port as request state
  (`ExecutionOptions::with_request_state`). A port used after its request ended
  returns `Unavailable`.
- The port does not clamp `timeout` to `max_execution_time`. PHP keeps counting
  while a native waits, and terminates a worker whose native waits past
  `max_execution_time` plus the hard timeout (exit status 124), so a caller
  reduces `timeout` by `Call::execution_time_remaining` first.
- A `HostReply` that nobody is waiting for is dropped without failing the
  reader; it skips the worker-identity check that every other frame must pass.
- `WorkerResponseFrame` and `WorkerInputFrame` are exhaustive, not
  `#[non_exhaustive]`: a new frame variant fails the host's build until the
  host handles it.
