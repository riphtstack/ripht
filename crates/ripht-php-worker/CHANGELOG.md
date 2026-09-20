# Changelog

## [0.1.0] - unreleased

Initial release of `ripht-php-worker`, the private bridge between a host and
the PHP worker processes it spawns. The crate owns the framed wire protocol,
request-frame validation, projection into a SAPI request, response sinks, and
the worker loop itself.

- Protocol v5: `WorkerInputFrame` and `WorkerResponseFrame`, the versioned
  handshake, and `PhpRequestFrame`. The version is checked on both sides — a
  worker refuses a mismatched init frame before announcing itself ready, so a
  host and a worker from different builds fail at the handshake rather than
  somewhere later in a request.
- `PhpWorker`: the worker loop, previously hand-rolled by each consumer. It
  owns the ordering rules the protocol depends on and that a consumer would
  otherwise have to rediscover — the engine is initialized *before* the ready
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
  and the worker stays available. Previously the loop propagated the error and
  the process died, taking every queued request in that worker with it.
- Host-selected function tracing is applied per request. An empty selection
  clears the patterns rather than arming an empty include set, and a refused
  selection leaves the previous one in force and the worker serving — the
  selection is host input, and one bad pattern is not grounds to lose a worker.
- Response sinks are single-threaded by construction: `ResponseSink` carries no
  `Send` bound and a sink never leaves the call it was moved into, so per-frame
  writes are serialized by the session rather than by a shared lock.

- Protocol v7: `PROTOCOL_VERSION` is 7 and `WORKER_TOKEN` is `worker-v7`, so a
  v6 host and a v7 worker refuse each other at the environment. Two frames are
  new — `WorkerResponseFrame::HostRequest` (worker to host) and
  `WorkerInputFrame::HostReply` (host to worker) — with the typed vocabulary
  `HostRequestKind`, `HostDecision`, `HostStatusFacts`, and the closed reason
  enums `HostDeferral` and `HostRefusal`. Each frame has its own size limit
  (`HOST_REQUEST_FRAME_LIMIT`, `HOST_REPLY_FRAME_LIMIT`), and `call_id` stays
  within 48 bits (`MAX_HOST_CALL_ID`) so it survives a PHP JSON round trip.
- `WorkerReady` gains `extensions`, an opaque fingerprint of the engine
  extensions linked into the worker. `PhpWorker::extension_fingerprint` sets it;
  the default, an empty string, means none. A handshake without the field
  decodes as empty, so a worker on another protocol version is refused by
  `WorkerReady::validate` with `ProtocolError::Version`.
- `ProtocolError::UnsupportedFrame` names a well-formed frame kind the receiving
  side does not implement. This worker refuses a `HostReply` with it: no native
  in the worker sends a host request, so no reply is awaited.

### Frame enums are deliberately exhaustive

`WorkerResponseFrame` and `WorkerInputFrame` are **not** `#[non_exhaustive]`,
and that is a decision rather than an omission.

`#[non_exhaustive]` exists so a library can add a variant without breaking
downstream matches. This crate is `publish = false` and a private path
dependency; the only consumer is the host in the same workspace. There is no
downstream to protect, so the attribute buys nothing — and it costs the one
thing the protocol most needs.

Applying it forces a wildcard arm into `ripht-host`'s frame matches, including
two that carry the comment *"present for exhaustiveness"* and exist precisely
to fail compilation when a variant is added. That failure mode is not
hypothetical: a frame variant added without a matching arm in the host's
sequence validator caused every traced request to kill its worker, and it
reached runtime because that particular match needed a structural catch-all
already. Where the compiler can still catch a missing arm, it should.

A new frame variant must break the host's build. That is the point.
