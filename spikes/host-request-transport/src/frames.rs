//! Spike-private frame kinds and the classifier that separates them from the
//! production response frames.

use ripht_php_protocol::WorkerIdentity;
use serde::{Deserialize, Serialize};

/// Response-transport `kind` values that only this spike emits.
pub const PRIVATE_RESPONSE_KINDS: [&str; 2] = ["host_request", "wait_ended"];

/// How a blocked native call ended, as PHP observes it.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitOutcome {
    /// The host's reply arrived.
    Reply,
    /// No reply arrived within the call's own timeout.
    Timeout,
    /// The host sent `Control::HostAbort` while the call was blocked.
    HostAbort,
    /// The host sent `Control::ClientClosed` while the call was blocked.
    ClientClosed,
    /// The request deadline elapsed while the call was blocked.
    DeadlineExceeded,
    /// The host closed the worker's stdin while the call was blocked.
    Shutdown,
    /// The request frame could not be written to the response transport.
    WriteFailed,
}

impl WaitOutcome {
    /// The wire and PHP-visible spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Reply => "reply",
            Self::Timeout => "timeout",
            Self::HostAbort => "host_abort",
            Self::ClientClosed => "client_closed",
            Self::DeadlineExceeded => "deadline_exceeded",
            Self::Shutdown => "shutdown",
            Self::WriteFailed => "write_failed",
        }
    }
}

/// Worker-to-host frames that are not part of protocol v6.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SpikeWorkerFrame {
    /// The native call asks the host for something and is about to block.
    HostRequest {
        /// Request the native is running inside.
        request_id: u64,
        /// Worker generation emitting the frame.
        identity: WorkerIdentity,
        /// Worker-local call counter; the reply must echo it.
        call_id: u64,
        /// What the PHP caller asked for.
        verb: String,
    },
    /// Measurement instrument: the native stopped waiting and is returning to
    /// PHP. Written before the return, so its arrival time bounds how long the
    /// worker took to notice a control frame or a reply.
    WaitEnded {
        /// Request the native ran inside.
        request_id: u64,
        /// Worker generation emitting the frame.
        identity: WorkerIdentity,
        /// The call that ended.
        call_id: u64,
        /// How it ended.
        outcome: WaitOutcome,
        /// Worker-side wait duration.
        waited_ns: u64,
    },
}

/// Host-to-worker frames that are not part of protocol v6.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SpikeHostFrame {
    /// The host's answer to one `host_request`.
    HostReply {
        /// Request the reply belongs to.
        request_id: u64,
        /// Worker generation the reply is addressed to.
        identity: WorkerIdentity,
        /// The `call_id` of the request being answered.
        call_id: u64,
        /// The host's decision.
        decision: String,
    },
}

/// Reads the `kind` tag of a JSON frame without decoding the rest.
///
/// Both demux and harness classify on this tag, so a frame is never decoded
/// as the wrong type and then reported as a protocol error.
pub fn frame_kind(payload: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct Probe {
        kind: String,
    }

    serde_json::from_slice::<Probe>(payload)
        .ok()
        .map(|probe| probe.kind)
}
