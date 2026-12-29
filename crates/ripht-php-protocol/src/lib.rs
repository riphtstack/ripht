#![warn(missing_docs)]

//! Internal wire protocol shared between Ripht's HTTP host (`ripht-host`) and
//! PHP worker processes (`ripht-php-worker`).
//!
//! > **Internal crate — no stability promise.** Application code should depend
//! > on the `ripht` crate instead. Wire formats, frame variants, and
//! > [`PROTOCOL_VERSION`] change whenever Ripht's host and worker evolve
//! > together.
//!
//! # What this crate contains
//!
//! This crate has no PHP dependency, does not spawn processes, and pulls in no
//! async runtime. It defines only the versioned message types and the framing
//! helpers shared across the pipe between host and worker:
//!
//! - **Transport and framing** ([`write_frame`], [`read_frame`],
//!   [`FrameBytes`], [`PROTOCOL_VERSION`], [`DEFAULT_FRAME_LIMIT`]): two 4-byte
//!   big-endian lengths, UTF-8 JSON, then a body's bytes as they are.
//! - **Worker lifecycle and HTTP responses** ([`WorkerInit`], [`WorkerReady`],
//!   [`WorkerStartupFailed`], [`WorkerInputFrame`], [`WorkerResponseFrame`],
//!   [`WorkerExecutionReport`]): handshake, request dispatch, streaming head/body
//!   frames, trace frames, and completion reports.
//! - **Fork-template pool messages** ([`TemplateInit`], [`TemplateCommand`],
//!   [`TemplateEvent`]): starting PHP once in a template process and forking
//!   workers that share OPcache.
//! - **HTTP request payloads** ([`PhpRequestFrame`], [`PhpRequestParts`],
//!   [`ConnectionMetadata`]): validated HTTP method, URI, headers, body, and
//!   resolved PHP script paths.
//! - **Mid-request host calls and control requests** ([`HostRequestKind`],
//!   [`HostDecision`], [`HostCallResult`], [`HostCallFailure`]): allowing a
//!   Rust function running inside PHP to ask the host for status, worker
//!   recycling, graceful drain, or a named host handler.
//!
//! # Example
//!
//! Encode and decode a framed message over any [`std::io::Write`] /
//! [`std::io::Read`] stream:
//!
//! ```rust
//! use std::num::{NonZeroU32, NonZeroU64};
//! use ripht_php_protocol::{
//!     WorkerControlAction, WorkerIdentity, WorkerInputFrame, read_frame, write_frame,
//! };
//!
//! let identity = WorkerIdentity::new(
//!     0,
//!     NonZeroU64::new(1).unwrap(),
//!     NonZeroU32::new(4242).unwrap(),
//! );
//! let frame = WorkerInputFrame::<()>::control(7, identity, WorkerControlAction::HostAbort);
//!
//! let mut wire = Vec::new();
//! write_frame(&mut wire, &frame)?;
//!
//! let decoded: WorkerInputFrame<()> = read_frame(&mut wire.as_slice())?.unwrap();
//! assert_eq!(decoded.kind(), "control");
//! assert_eq!(decoded.request_id(), Some(7));
//! # Ok::<(), ripht_php_protocol::ProtocolError>(())
//! ```

mod frame;
mod header_values;
mod host_call;
mod host_request;
mod request;

pub use frame::*;
pub use host_call::*;
pub use host_request::*;
pub use request::*;
