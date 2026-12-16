//! Host calls: a native function blocked inside a request asks the host to run
//! a named handler on a byte payload and answer with bytes.
//!
//! The frames that carry these types are
//! [`WorkerResponseFrame::HostCall`](crate::WorkerResponseFrame::HostCall) and
//! [`WorkerInputFrame::HostCallReply`](crate::WorkerInputFrame::HostCallReply).
//! This module owns the result vocabulary and the size bounds; which names exist
//! and what their payloads mean is the host's business.

use serde::{Deserialize, Serialize};

use crate::frame::ProtocolError;

/// Largest payload a host call or its reply carries, in bytes: 1 MiB.
///
/// Each side checks a payload against it before it writes and after it decodes.
pub const HOST_CALL_PAYLOAD_LIMIT: usize = 1024 * 1024;

/// Longest failure message a reply carries, in bytes; a longer one is cut.
pub const HOST_CALL_MESSAGE_LIMIT: usize = 1024;

/// Largest encoded host call or host call reply frame.
///
/// Bytes travel as a JSON array of integers, at most four characters each, so a
/// frame holds four times [`HOST_CALL_PAYLOAD_LIMIT`] plus its fixed fields. The
/// host reads a frame under [`DEFAULT_FRAME_LIMIT`](crate::DEFAULT_FRAME_LIMIT)
/// and refuses a decoded host call frame larger than this before handling it, so
/// this bounds what is handled, not what is read.
pub const HOST_CALL_FRAME_LIMIT: usize = 4 * HOST_CALL_PAYLOAD_LIMIT + 16 * 1024;

/// Why a host call ended without a payload.
///
/// Names and numbers are a public contract: PHP sees the name at the start of
/// the exception message and the number as its code, and a retired number is
/// never reused. The table is documented in
/// [Host calls](https://github.com/riphtstack/ripht/blob/main/docs/extending.md#host-calls).
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostCallFailure {
    /// No handler is registered under the name.
    UnknownCall,
    /// The handler returned an error.
    HandlerFailed,
    /// The handler panicked.
    HandlerPanicked,
    /// A payload is longer than [`HOST_CALL_PAYLOAD_LIMIT`].
    PayloadTooLarge,
    /// The name breaks the naming rule.
    InvalidName,
    /// Too little `max_execution_time` was left to send the call.
    ExecutionTime,
    /// The call's own wait ran out, and the handler was aborted.
    Timeout,
    /// The request's deadline passed.
    DeadlineExceeded,
    /// The client closed the connection.
    ClientClosed,
    /// The host aborted the request.
    HostAbort,
    /// The host is shutting down, or its stream to the worker ended.
    ShuttingDown,
    /// Another host call or host request on the request is still waiting.
    Busy,
    /// The request has no host port, as under an in-process or CLI run.
    NoPort,
}

impl HostCallFailure {
    /// Returns the stable wire and PHP-visible name.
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

    /// Returns the stable number PHP sees as the exception code.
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

/// How one host call ended.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum HostCallResult {
    /// The handler's bytes.
    Ok {
        /// At most [`HOST_CALL_PAYLOAD_LIMIT`] bytes.
        payload: Vec<u8>,
    },
    /// The call ended without a payload.
    Failed {
        /// Why.
        reason: HostCallFailure,
        /// What happened, at most [`HOST_CALL_MESSAGE_LIMIT`] bytes.
        message: String,
    },
}

impl HostCallResult {
    /// A failure whose message is cut to [`HOST_CALL_MESSAGE_LIMIT`] bytes on a
    /// character boundary.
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

/// Checks a host call payload against [`HOST_CALL_PAYLOAD_LIMIT`].
///
/// # Errors
///
/// [`ProtocolError::PayloadTooLarge`] when `payload` is longer.
pub fn validate_host_call_payload(payload: &[u8]) -> Result<(), ProtocolError> {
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
        WorkerIdentity, WorkerInputFrame, WorkerResponseFrame, encode_frame_with_limit, read_frame,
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
        assert_eq!(decoded.request_id(), 9);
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
            json!({"outcome": "ok", "payload": [0, 255]})
        );
        assert_eq!(
            json!(HostCallResult::failed(HostCallFailure::Timeout, "slow")),
            json!({"outcome": "failed", "reason": "timeout", "message": "slow"})
        );
    }

    /// The worst case of each frame: every id at its maximum, a 64-byte name,
    /// 1 MiB of `0xff` (four characters a byte), and the longest message made
    /// of characters JSON escapes as six.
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

        assert!(encode_frame_with_limit(&call, HOST_CALL_FRAME_LIMIT).is_ok());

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

            assert!(encode_frame_with_limit(&reply, HOST_CALL_FRAME_LIMIT).is_ok());
        }
    }

    #[test]
    fn a_payload_one_byte_over_the_limit_is_refused() {
        assert!(validate_host_call_payload(&vec![0; HOST_CALL_PAYLOAD_LIMIT]).is_ok());

        let error = validate_host_call_payload(&vec![0; HOST_CALL_PAYLOAD_LIMIT + 1])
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
