# Changelog

## [0.4.0-beta.15] - 2026-12-29

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.14] - 2026-12-29

### Breaking changes

- `PROTOCOL_VERSION` is 12 and `WORKER_TOKEN` is `worker-v12`. Host and worker
  need the same protocol version.
- After the handshake, a frame is two lengths, its JSON and then the raw bytes
  of a body or payload. Handshake frames stay one length and JSON.
- `read_frame` and `write_frame` need `FrameBytes`, and `PhpRequestParts::body`
  is a `Vec<u8>`.
- `WorkerResponseFrame::Head` holds response header values as bytes
  (`Vec<(String, Vec<u8>)>`). In the JSON, a request or response header value is
  a string with one character per byte.
- `WorkerResponseFrame::request_id` returns `Option<u64>`: a `ChildrenReady`
  frame belongs to no request.
- `HOST_CALL_FRAME_LIMIT` is 1 MiB and 16 KiB, and `DEFAULT_FRAME_LIMIT` is 129
  MiB.
- `PHP_REQUEST_FRAME_VERSION` is `4`. `PhpDevelopmentServer::links_leave_root`,
  `PhpDevelopmentServer::server_name`, `PhpRequestFrame::development_server` and
  `WorkerReady::extension_fingerprint` are required in the JSON.
- `ProtocolError::source` does not repeat the I/O or JSON error that the text
  already holds.

#### Renamed or replaced

| Old | New |
| --- | --- |
| `WorkerReady::extensions` | `WorkerReady::extension_fingerprint` |
| `WorkerReady::validate` | `WorkerReady::ensure_valid` |
| `WorkerStartupFailed::validate` | `WorkerStartupFailed::ensure_valid` |
| `WorkerInputFrame::Request::trace` | `WorkerInputFrame::Request::traced` |
| `WorkerInputFrame::Configure` (`"configure"`) | `WorkerInputFrame::ConfigureTrace` (`"configure_trace"`) |
| `WorkerInputFrame::Configure::generation` | `WorkerInputFrame::ConfigureTrace::revision` |
| `WorkerResponseFrame::TraceSelectionRefused::generation` | `WorkerResponseFrame::TraceSelectionRefused::revision` |
| `ProtocolError::TraceSelectionGeneration` | `ProtocolError::TraceSelectionRevision` |
| `WorkerExecutionReport::php_success` | `WorkerExecutionReport::succeeded` |
| `WireTraceNode` | `WorkerTraceNode` |
| `HostPhase::Cancelling` (`"cancelling"`) | `HostPhase::Canceling` (`"canceling"`) |
| `PhpRequestRouter::then_script` | `PhpRequestRouter::runs_script_on_decline` |
| `PhpRequestFrame::validate` | `PhpRequestFrame::ensure_valid` |
| `ConnectionMetadata::tls` | `ConnectionMetadata::is_tls`, still `"tls"` in the JSON |
| `validate_worker_request_size_with_limit` | `ensure_worker_request_size_with_limit` |
| `validate_host_call_payload` | `ensure_host_call_payload` |
| `encode_frame_with_limit` | `encode_frame_start` |

#### Removed

- `ShutdownRelay`, and the `shutdown` field of `WorkerResponseFrame::Head`,
  `ResponseEnd` and `RequestDone`. A worker asks its host to stop with
  `HostRequestKind::Drain`.
- `validate_host_request_frame_size`, `validate_host_reply_frame_size`,
  `validate_worker_body_frame_size_with_limit` and
  `worker_body_frame_chunk_capacity_with_limit`. `write_frame` returns
  `ProtocolError::FrameTooLarge` for a frame over the limit.

### Added

- `FrameBytes`: a message returns the bytes that follow its JSON, and takes them
  back when it is read. `PhpRequestFrame`, `WorkerInputFrame`,
  `WorkerResponseFrame`, `HostCallResult`, `TemplateCommand`, `TemplateEvent`
  and `()` implement it.
- `FrameLengths`, `encode_frame_start` and `decode_frame` write and read a frame
  in parts. `ProtocolError::UnexpectedBytes` reports bytes for a message that
  has no field for them.
- `decode_versioned_frame`, `read_versioned_frame` and `write_versioned_frame`
  for handshake frames. Reading checks `protocol` before it decodes the rest.
- `MAX_BODY_BYTES` (128 MiB), the largest request body or buffered response.
- `WorkerResponseFrame::ChildrenReady` (`"children_ready"`) reports how many PHP
  children a worker started ahead of requests.
- `WorkerExecutionReport::messages_left_out` counts the messages of a request
  that its report leaves out.
- `PhpRequestFrame::take_body` moves the body out of a request.
- `is_event_stream` reports whether response headers declare an event stream.

## [0.4.0-beta.13] - 2026-12-28

### Added

- `has_php_extension` reports whether a path ends in `.php`, in any letter case.

## [0.4.0-beta.12] - 2026-12-27

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.11] - 2026-12-27

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.10] - 2026-12-26

### Added
- `WORKER_ROLL_ENV` names the variable that tells a Windows worker which roll
  of its pool it was started in.
- `console_closing_event` names the event a Windows worker sets when the
  console it shares with its host starts closing.

## [0.4.0-beta.9] - 2026-12-26

### Added
- `WORKER_CHANNEL_ENV` (`RIPHT_WORKER_CHANNEL`) names the environment variable
  that passes a Windows worker its request and response pipes.

## [0.4.0-beta.8] - 2026-12-26

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.6] - 2026-12-21

### Added
- `PhpDevelopmentServer::links_leave_root`, false when a frame omits it: the
  script may be reached through a link that leads out of the document root.

## [0.4.0-beta.5] - 2026-12-20

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.4] - 2026-12-18

### Added
- Host calls: `WorkerResponseFrame::HostCall { request_id, identity, call_id,
  name, payload, wait_ms }` and `WorkerInputFrame::HostCallReply { request_id,
  identity, call_id, result }`, with `HostCallResult` (`ok` with a payload, or
  `failed` with a reason and message) and `HostCallFailure`, whose thirteen
  reasons keep fixed names and numbers 1 to 13 (`code`, `number`).
  `HOST_CALL_PAYLOAD_LIMIT` (1 MiB), `HOST_CALL_FRAME_LIMIT`,
  `HOST_CALL_MESSAGE_LIMIT`, `validate_host_call_payload`, and
  `ProtocolError::PayloadTooLarge`.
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
- **Breaking:** `PROTOCOL_VERSION` is 11 and `WORKER_TOKEN` is `worker-v11`;
  a worker or template from protocol 10 is refused at its handshake. A worker
  may send `WorkerStartupFailed` in place of `WorkerReady`, then exit;
  `WorkerStartupFailed::validate` checks it as `WorkerReady::validate` does.

## [0.4.0-beta.3] - 2026-12-13

### Added
- First release: the versioned wire contract between Ripht hosts and PHP workers (internal).
