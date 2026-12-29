//! Wire types and size limits for worker-to-host custom handler calls.
//!
//! While PHP is running inside a request, a registered Rust function can ask
//! the parent host process to execute a named handler on a byte payload and
//! return bytes. Those messages travel on
//! [`WorkerResponseFrame::HostCall`](crate::WorkerResponseFrame::HostCall) and
//! [`WorkerInputFrame::HostCallReply`](crate::WorkerInputFrame::HostCallReply).
//!
//! This module defines the reply enum ([`HostCallResult`]), stable error codes
//! ([`HostCallFailure`]), and payload/frame size limits. Handler registration
//! and payload semantics live in the host.

use serde::{Deserialize, Serialize};

use crate::frame::{FrameBytes, ProtocolError};

/// Maximum byte length of a host call's request or reply payload (1 MiB).
///
/// Both host and worker enforce this bound with [`ensure_host_call_payload`]
/// before encoding and after decoding.
pub const HOST_CALL_PAYLOAD_LIMIT: usize = 1024 * 1024;

/// Maximum UTF-8 byte length of an error message inside
/// [`HostCallResult::Failed`]; [`HostCallResult::failed`] truncates longer
/// messages on a UTF-8 character boundary.
pub const HOST_CALL_MESSAGE_LIMIT: usize = 1024;

/// Maximum length of a `HostCall` or `HostCallReply` frame:
/// [`HOST_CALL_PAYLOAD_LIMIT`] and 16 KiB for the JSON before the payload.
///
/// The host reads frames up to [`DEFAULT_FRAME_LIMIT`](crate::DEFAULT_FRAME_LIMIT)
/// and rejects decoded host-call frames larger than this before dispatching
/// them.
pub const HOST_CALL_FRAME_LIMIT: usize = HOST_CALL_PAYLOAD_LIMIT + 16 * 1024;

/// Stable reason a host call failed instead of returning a byte payload.
///
/// Both [`code`](Self::code) and [`number`](Self::number) are visible to PHP
/// code: when a host call fails, the PHP exception message starts with the
/// snake_case code name and its exception code (`$e->getCode()`) is the
/// integer number. Retired numbers are never reused.
///
/// | Variant | Wire / PHP code | Exception number | Meaning |
/// | --- | --- | ---: | --- |
/// | [`UnknownCall`](Self::UnknownCall) | `unknown_call` | `1` | No handler is registered under that name. |
/// | [`HandlerFailed`](Self::HandlerFailed) | `handler_failed` | `2` | The host handler returned an error. |
/// | [`HandlerPanicked`](Self::HandlerPanicked) | `handler_panicked` | `3` | The host handler panicked. |
/// | [`PayloadTooLarge`](Self::PayloadTooLarge) | `payload_too_large` | `4` | Request or reply payload exceeded [`HOST_CALL_PAYLOAD_LIMIT`]. |
/// | [`InvalidName`](Self::InvalidName) | `invalid_name` | `5` | Handler name violated the host's naming rules. |
/// | [`ExecutionTime`](Self::ExecutionTime) | `execution_time` | `6` | Remaining PHP `max_execution_time` was too short to send the call. |
/// | [`Timeout`](Self::Timeout) | `timeout` | `7` | The call's `wait_ms` timeout elapsed and the handler was aborted. |
/// | [`DeadlineExceeded`](Self::DeadlineExceeded) | `deadline_exceeded` | `8` | The enclosing HTTP request deadline elapsed. |
/// | [`ClientClosed`](Self::ClientClosed) | `client_closed` | `9` | The HTTP client disconnected. |
/// | [`HostAbort`](Self::HostAbort) | `host_abort` | `10` | The host canceled the request. |
/// | [`ShuttingDown`](Self::ShuttingDown) | `shutting_down` | `11` | The host is shutting down or closed the worker pipe. |
/// | [`Busy`](Self::Busy) | `busy` | `12` | Another host call or host request is already in flight on this request. |
/// | [`NoPort`](Self::NoPort) | `no_port` | `13` | No host IPC channel exists (for example, in-process or CLI execution). |
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostCallFailure {
    /// No handler is registered under the requested name (`unknown_call`, `1`).
    UnknownCall,
    /// The registered host handler returned an error (`handler_failed`, `2`).
    HandlerFailed,
    /// The registered host handler panicked (`handler_panicked`, `3`).
    HandlerPanicked,
    /// Request or reply payload exceeded [`HOST_CALL_PAYLOAD_LIMIT`]
    /// (`payload_too_large`, `4`).
    PayloadTooLarge,
    /// The requested handler name broke naming rules (`invalid_name`, `5`).
    InvalidName,
    /// Too little PHP `max_execution_time` remained to issue the call
    /// (`execution_time`, `6`).
    ExecutionTime,
    /// The call's own `wait_ms` timeout expired and the handler was aborted
    /// (`timeout`, `7`).
    Timeout,
    /// The enclosing HTTP request deadline expired (`deadline_exceeded`, `8`).
    DeadlineExceeded,
    /// The HTTP client closed the connection (`client_closed`, `9`).
    ClientClosed,
    /// The host explicitly aborted the request (`host_abort`, `10`).
    HostAbort,
    /// The host is shutting down or closed the worker stream
    /// (`shutting_down`, `11`).
    ShuttingDown,
    /// Another host call or host request is already awaiting a reply on this
    /// request (`busy`, `12`).
    Busy,
    /// Execution has no parent host channel, such as an in-process or CLI run
    /// (`no_port`, `13`).
    NoPort,
}

impl HostCallFailure {
    /// Returns the stable snake_case wire and PHP-visible error code string.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::UnknownCall => "unknown_call",
            Self::HandlerFailed => "handler_failed",
            Self::HandlerPanicked => "handler_panicked",
            Self::PayloadTooLarge => "payload_too_large",
            Self::InvalidName => "invalid_name",
            Self::ExecutionTime => "execution_time",
            Self::Timeout => "timeout",
            Self::DeadlineExceeded => "deadline_exceeded",
            Self::ClientClosed => "client_closed",
            Self::HostAbort => "host_abort",
            Self::ShuttingDown => "shutting_down",
            Self::Busy => "busy",
            Self::NoPort => "no_port",
        }
    }

    /// Returns the stable numeric error code exposed to PHP as
    /// `$exception->getCode()`.
    #[must_use]
    pub const fn number(self) -> i64 {
        match self {
            Self::UnknownCall => 1,
            Self::HandlerFailed => 2,
            Self::HandlerPanicked => 3,
            Self::PayloadTooLarge => 4,
            Self::InvalidName => 5,
            Self::ExecutionTime => 6,
            Self::Timeout => 7,
            Self::DeadlineExceeded => 8,
            Self::ClientClosed => 9,
            Self::HostAbort => 10,
            Self::ShuttingDown => 11,
            Self::Busy => 12,
            Self::NoPort => 13,
        }
    }
}

/// Outcome returned by the host in [`WorkerInputFrame::HostCallReply`](crate::WorkerInputFrame::HostCallReply).
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum HostCallResult {
    /// The handler succeeded and returned raw response bytes.
    Ok {
        /// Handler output, at most [`HOST_CALL_PAYLOAD_LIMIT`] bytes, sent
        /// after the JSON.
        #[serde(skip)]
        payload: Vec<u8>,
    },
    /// The call failed without returning a payload.
    Failed {
        /// Machine-readable failure classification.
        reason: HostCallFailure,
        /// Human-readable diagnostic text, at most [`HOST_CALL_MESSAGE_LIMIT`]
        /// bytes.
        message: String,
    },
}

impl FrameBytes for HostCallResult {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Ok { payload } => payload,
            Self::Failed { .. } => &[],
        }
    }

    fn bytes_mut(&mut self) -> Option<&mut Vec<u8>> {
        match self {
            Self::Ok { payload } => Some(payload),
            Self::Failed { .. } => None,
        }
    }
}

impl HostCallResult {
    /// Builds [`HostCallResult::Failed`], truncating `message` to at most
    /// [`HOST_CALL_MESSAGE_LIMIT`] bytes on a valid UTF-8 character boundary.
    #[must_use]
    pub fn failed(reason: HostCallFailure, message: impl Into<String>) -> Self {
        let mut message = message.into();

        if message.len() > HOST_CALL_MESSAGE_LIMIT {
            let end = (0..=HOST_CALL_MESSAGE_LIMIT)
                .rev()
                .find(|end| message.is_char_boundary(*end))
                .unwrap_or(0);

            message.truncate(end);
        }

        Self::Failed { reason, message }
    }
}

/// Verifies that a host-call request or reply payload does not exceed
/// [`HOST_CALL_PAYLOAD_LIMIT`].
///
/// # Errors
///
/// Returns [`ProtocolError::PayloadTooLarge`] if `payload.len() > HOST_CALL_PAYLOAD_LIMIT`.
pub fn ensure_host_call_payload(payload: &[u8]) -> Result<(), ProtocolError> {
    if payload.len() > HOST_CALL_PAYLOAD_LIMIT {
        return Err(ProtocolError::PayloadTooLarge {
            length: payload.len(),
            limit: HOST_CALL_PAYLOAD_LIMIT,
        });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU32, NonZeroU64};

    use serde_json::json;

    use super::*;
    use crate::frame::{
        WorkerIdentity, WorkerInputFrame, WorkerResponseFrame, encode_frame_start, read_frame,
        write_frame,
    };
    use crate::host_request::MAX_HOST_CALL_ID;

    fn identity() -> WorkerIdentity {
        WorkerIdentity::new(
            2,
            NonZeroU64::new(5).expect("generation"),
            NonZeroU32::new(77).expect("pid"),
        )
    }

    fn maximum_identity() -> WorkerIdentity {
        WorkerIdentity::new(u32::MAX, NonZeroU64::MAX, NonZeroU32::MAX)
    }

    #[test]
    fn both_frames_round_trip() {
        let bytes: Vec<u8> = (0..=u8::MAX).collect();
        let call = WorkerResponseFrame::HostCall {
            request_id: 9,
            identity: identity(),
            call_id: 41,
            name: "thumbnail".to_string(),
            payload: bytes.clone(),
            wait_ms: 2_000,
        };
        let mut wire = Vec::new();

        write_frame(&mut wire, &call).expect("write call");

        let decoded = read_frame::<WorkerResponseFrame>(&mut wire.as_slice())
            .expect("read call")
            .expect("call frame");

        assert_eq!(decoded.kind(), "host_call");
        assert_eq!(decoded.request_id(), Some(9));
        assert_eq!(decoded.identity(), identity());
        assert!(matches!(
            decoded,
            WorkerResponseFrame::HostCall { call_id: 41, name, payload, wait_ms: 2_000, .. }
                if name == "thumbnail" && payload == bytes
        ));

        for result in [
            HostCallResult::Ok { payload: bytes },
            HostCallResult::failed(HostCallFailure::HandlerFailed, "no thumbnail"),
        ] {
            let reply = WorkerInputFrame::<()>::host_call_reply(9, identity(), 41, result.clone());
            let mut wire = Vec::new();

            write_frame(&mut wire, &reply).expect("write reply");

            let decoded = read_frame::<WorkerInputFrame<()>>(&mut wire.as_slice())
                .expect("read reply")
                .expect("reply frame");

            assert_eq!(decoded.kind(), "host_call_reply");
            assert_eq!(decoded.request_id(), Some(9));
            assert!(matches!(
                decoded,
                WorkerInputFrame::HostCallReply { call_id: 41, result: decoded, .. }
                    if decoded == result
            ));
        }
    }

    #[test]
    fn results_have_a_fixed_wire_shape() {
        assert_eq!(
            json!(HostCallResult::Ok {
                payload: vec![0, 255]
            }),
            json!({"outcome": "ok"})
        );
        assert_eq!(
            json!(HostCallResult::failed(HostCallFailure::Timeout, "slow")),
            json!({"outcome": "failed", "reason": "timeout", "message": "slow"})
        );
    }

    /// The worst case of each frame: every id at its maximum, a 64-byte name,
    /// 1 MiB of payload, and the longest message made of characters JSON
    /// escapes as six.
    #[test]
    fn a_one_mebibyte_payload_fits_the_frame_bound() {
        let payload = vec![u8::MAX; HOST_CALL_PAYLOAD_LIMIT];
        let call = WorkerResponseFrame::HostCall {
            request_id: u64::MAX,
            identity: maximum_identity(),
            call_id: MAX_HOST_CALL_ID,
            name: "x".repeat(64),
            payload: payload.clone(),
            wait_ms: u64::MAX,
        };

        assert!(encode_frame_start(&call, HOST_CALL_PAYLOAD_LIMIT, HOST_CALL_FRAME_LIMIT).is_ok());

        for result in [
            HostCallResult::Ok { payload },
            HostCallResult::failed(
                HostCallFailure::HandlerFailed,
                "\u{1}".repeat(HOST_CALL_MESSAGE_LIMIT),
            ),
        ] {
            let reply = WorkerInputFrame::<()>::host_call_reply(
                u64::MAX,
                maximum_identity(),
                MAX_HOST_CALL_ID,
                result,
            );

            assert!(encode_frame_start(&reply, reply.bytes().len(), HOST_CALL_FRAME_LIMIT).is_ok());
        }
    }

    #[test]
    fn a_payload_one_byte_over_the_limit_is_refused() {
        assert!(ensure_host_call_payload(&vec![0; HOST_CALL_PAYLOAD_LIMIT]).is_ok());

        let error = ensure_host_call_payload(&vec![0; HOST_CALL_PAYLOAD_LIMIT + 1])
            .expect_err("over the limit");

        assert!(matches!(
            error,
            ProtocolError::PayloadTooLarge {
                length,
                limit: HOST_CALL_PAYLOAD_LIMIT,
            } if length == HOST_CALL_PAYLOAD_LIMIT + 1
        ));
    }

    #[test]
    fn a_long_message_is_cut_on_a_character_boundary() {
        let HostCallResult::Failed { message, .. } =
            HostCallResult::failed(HostCallFailure::HandlerFailed, "é".repeat(600))
        else {
            panic!("a failure");
        };

        assert_eq!(message.len(), HOST_CALL_MESSAGE_LIMIT);
        assert_eq!(message, "é".repeat(512));

        let HostCallResult::Failed { message, .. } = HostCallResult::failed(
            HostCallFailure::HandlerFailed,
            format!("a{}", "é".repeat(600)),
        ) else {
            panic!("a failure");
        };

        assert_eq!(message.len(), HOST_CALL_MESSAGE_LIMIT - 1);
    }

    /// Renumbering or renaming a reason breaks PHP callers, so every pair is
    /// pinned here and the wire spelling is the PHP-visible one.
    #[test]
    fn every_reason_keeps_its_name_and_number() {
        let table = [
            (HostCallFailure::UnknownCall, "unknown_call", 1),
            (HostCallFailure::HandlerFailed, "handler_failed", 2),
            (HostCallFailure::HandlerPanicked, "handler_panicked", 3),
            (HostCallFailure::PayloadTooLarge, "payload_too_large", 4),
            (HostCallFailure::InvalidName, "invalid_name", 5),
            (HostCallFailure::ExecutionTime, "execution_time", 6),
            (HostCallFailure::Timeout, "timeout", 7),
            (HostCallFailure::DeadlineExceeded, "deadline_exceeded", 8),
            (HostCallFailure::ClientClosed, "client_closed", 9),
            (HostCallFailure::HostAbort, "host_abort", 10),
            (HostCallFailure::ShuttingDown, "shutting_down", 11),
            (HostCallFailure::Busy, "busy", 12),
            (HostCallFailure::NoPort, "no_port", 13),
        ];

        for (reason, code, number) in table {
            assert_eq!((reason.code(), reason.number()), (code, number));
            assert_eq!(json!(reason), json!(code));
        }
    }
}
