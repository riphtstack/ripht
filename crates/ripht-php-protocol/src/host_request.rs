//! Host requests: what a worker's native function may ask of the host, and the
//! typed answers the host may give.
//!
//! The frames that carry these types are
//! [`WorkerResponseFrame::HostRequest`](crate::WorkerResponseFrame::HostRequest)
//! and [`WorkerInputFrame::HostReply`](crate::WorkerInputFrame::HostReply). This
//! module owns only the vocabulary and its size bounds; it holds no host
//! policy. Nothing here names a process id, generation, slot, or cursor, so a
//! decision can be shown to PHP without leaking host internals.

use serde::{Deserialize, Serialize};

use crate::frame::{
    ProtocolError, WorkerIdentity, WorkerInputFrame, WorkerResponseFrame,
    validate_frame_size_with_limit,
};

/// Largest `call_id` a host request may carry: 48 bits.
///
/// PHP reads JSON integers as 64-bit values but only round-trips them exactly
/// below 2^53, and turns anything above `PHP_INT_MAX` into a float. A worker
/// that exposes a `call_id` to PHP therefore keeps it within 48 bits.
pub const MAX_HOST_CALL_ID: u64 = (1 << 48) - 1;

/// Maximum encoded worker-to-host host request frame.
///
/// The frame holds only fixed-width fields, so its worst case is a few hundred
/// bytes; the limit is far below [`DEFAULT_FRAME_LIMIT`](crate::DEFAULT_FRAME_LIMIT)
/// so a host request can never be mistaken for a bulk transfer.
pub const HOST_REQUEST_FRAME_LIMIT: usize = 1024;

/// Maximum encoded host-to-worker host reply frame.
///
/// Sized for the largest decision, [`HostDecision::Status`], with headroom.
pub const HOST_REPLY_FRAME_LIMIT: usize = 2048;

/// What a native function asks the host to do.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostRequestKind {
    /// Reads the host's current status facts.
    Status,
    /// Starts a graceful, terminal shutdown of the host.
    ///
    /// A repeat while the host is already draining is answered
    /// [`HostDecision::Accepted`], not refused.
    Drain,
    /// Retires the worker generation that made the request.
    ///
    /// Addresses only the requesting worker's own identity. The pool starts a
    /// replacement once the current request completes.
    RecycleWorker,
}

impl HostRequestKind {
    /// Returns the stable wire and PHP-visible name.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Drain => "drain",
            Self::RecycleWorker => "recycle_worker",
        }
    }
}

/// Host shutdown progression, as reported in [`HostStatusFacts`].
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostPhase {
    /// The host accepts new work.
    Running,
    /// New work is refused while admitted work completes.
    Draining,
    /// Active requests are being canceled.
    Cancelling,
    /// Remaining workers are being terminated immediately.
    Forced,
    /// All work and workers have stopped.
    Stopped,
}

impl HostPhase {
    /// Returns the stable wire and PHP-visible name.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Draining => "draining",
            Self::Cancelling => "cancelling",
            Self::Forced => "forced",
            Self::Stopped => "stopped",
        }
    }
}

/// Worker slots by observable state.
///
/// One field per host worker state, in the host's own order, so the counts sum
/// to the number of worker slots.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct HostWorkerCounts {
    /// Generations that are spawning or handshaking.
    pub starting: u32,
    /// Workers that can accept a lease.
    pub idle: u32,
    /// Workers that own one request lease.
    pub leased: u32,
    /// Workers that finish admitted work but accept no new work.
    pub draining: u32,
    /// Worker processes that are being stopped.
    pub stopping: u32,
    /// Live workers that cannot accept work.
    pub unavailable: u32,
    /// Slots with no live process that will not restart.
    pub dead: u32,
}

/// Host facts answering [`HostRequestKind::Status`].
///
/// A projection of the host's status for PHP: it carries no process id,
/// generation, cursor, or slot identifier.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct HostStatusFacts {
    /// Shutdown progression.
    pub phase: HostPhase,
    /// Whether the host currently admits new work.
    pub admits_work: bool,
    /// Admitted requests awaiting a worker lease.
    pub queued: u32,
    /// Worker slots by state.
    pub workers: HostWorkerCounts,
    /// Detached response-completion failures the host has observed.
    pub background_failures: u32,
}

/// Why the host could not answer yet.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostDeferral {
    /// The host had no capacity to act inside its bound; repeating the request
    /// later may succeed.
    Busy,
    /// The host's own bounded wait for the answer expired.
    TimedOut,
}

impl HostDeferral {
    /// Returns the stable wire and PHP-visible name.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::TimedOut => "timed_out",
        }
    }
}

/// Why the host declined a request.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostRefusal {
    /// The request names a worker identity the host no longer holds.
    StaleIdentity,
    /// The host has stopped, or is stopping in a way that leaves the request
    /// nothing to act on.
    ShuttingDown,
    /// The host does not implement this request kind.
    NotSupported,
    /// Host policy declined the request for a reason it does not classify.
    Rejected,
}

impl HostRefusal {
    /// Returns the stable wire and PHP-visible name.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::StaleIdentity => "stale_identity",
            Self::ShuttingDown => "shutting_down",
            Self::NotSupported => "not_supported",
            Self::Rejected => "rejected",
        }
    }
}

/// The host's answer to one host request.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum HostDecision {
    /// The host took the action.
    Accepted,
    /// The host could not answer in time; the request may be repeated.
    Deferred {
        /// Why the host deferred.
        reason: HostDeferral,
    },
    /// The host declined the request.
    Refused {
        /// Why the host refused.
        reason: HostRefusal,
    },
    /// The host's status facts, answering [`HostRequestKind::Status`].
    Status(HostStatusFacts),
}

/// Validates one host request against [`HOST_REQUEST_FRAME_LIMIT`].
///
/// # Errors
///
/// - [`ProtocolError::FrameTooLarge`] — the encoded frame exceeds the limit.
/// - [`ProtocolError::Json`] — JSON encoding failed while measuring the frame.
pub fn validate_host_request_frame_size(
    request_id: u64,
    identity: WorkerIdentity,
    call_id: u64,
    request: HostRequestKind,
) -> Result<(), ProtocolError> {
    validate_frame_size_with_limit(
        &WorkerResponseFrame::HostRequest {
            request_id,
            identity,
            call_id,
            request,
        },
        HOST_REQUEST_FRAME_LIMIT,
    )
}

/// Validates one host reply against [`HOST_REPLY_FRAME_LIMIT`].
///
/// # Errors
///
/// - [`ProtocolError::FrameTooLarge`] — the encoded frame exceeds the limit.
/// - [`ProtocolError::Json`] — JSON encoding failed while measuring the frame.
pub fn validate_host_reply_frame_size(
    request_id: u64,
    identity: WorkerIdentity,
    call_id: u64,
    decision: HostDecision,
) -> Result<(), ProtocolError> {
    validate_frame_size_with_limit(
        &WorkerInputFrame::<()>::host_reply(request_id, identity, call_id, decision),
        HOST_REPLY_FRAME_LIMIT,
    )
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU32, NonZeroU64};

    use serde_json::json;

    use super::*;
    use crate::frame::{read_frame, write_frame};

    const KINDS: [HostRequestKind; 3] = [
        HostRequestKind::Status,
        HostRequestKind::Drain,
        HostRequestKind::RecycleWorker,
    ];
    const PHASES: [HostPhase; 5] = [
        HostPhase::Running,
        HostPhase::Draining,
        HostPhase::Cancelling,
        HostPhase::Forced,
        HostPhase::Stopped,
    ];
    const DEFERRALS: [HostDeferral; 2] = [HostDeferral::Busy, HostDeferral::TimedOut];
    const REFUSALS: [HostRefusal; 4] = [
        HostRefusal::StaleIdentity,
        HostRefusal::ShuttingDown,
        HostRefusal::NotSupported,
        HostRefusal::Rejected,
    ];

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

    fn maximum_status() -> HostStatusFacts {
        HostStatusFacts {
            phase: HostPhase::Cancelling,
            admits_work: false,
            queued: u32::MAX,
            workers: HostWorkerCounts {
                starting: u32::MAX,
                idle: u32::MAX,
                leased: u32::MAX,
                draining: u32::MAX,
                stopping: u32::MAX,
                unavailable: u32::MAX,
                dead: u32::MAX,
            },
            background_failures: u32::MAX,
        }
    }

    fn every_decision() -> Vec<HostDecision> {
        let mut decisions = vec![HostDecision::Accepted];

        decisions.extend(DEFERRALS.map(|reason| HostDecision::Deferred { reason }));
        decisions.extend(REFUSALS.map(|reason| HostDecision::Refused { reason }));
        decisions.push(HostDecision::Status(maximum_status()));

        decisions
    }

    /// `code()` is the serde spelling, so the stable name and the wire name
    /// cannot drift apart.
    #[test]
    fn codes_are_the_wire_spelling() {
        for kind in KINDS {
            assert_eq!(json!(kind), json!(kind.code()));
        }

        for phase in PHASES {
            assert_eq!(json!(phase), json!(phase.code()));
        }

        for reason in DEFERRALS {
            assert_eq!(json!(reason), json!(reason.code()));
        }

        for reason in REFUSALS {
            assert_eq!(json!(reason), json!(reason.code()));
        }
    }

    #[test]
    fn every_kind_and_phase_survives_the_wire() {
        for kind in KINDS {
            let decoded: HostRequestKind =
                serde_json::from_value(json!(kind)).expect("decode kind");

            assert_eq!(decoded, kind);
        }

        for phase in PHASES {
            let decoded: HostPhase = serde_json::from_value(json!(phase)).expect("decode phase");

            assert_eq!(decoded, phase);
        }
    }

    #[test]
    fn every_decision_and_reason_round_trips_in_a_reply_frame() {
        for decision in every_decision() {
            let frame = WorkerInputFrame::<()>::host_reply(9, identity(), 41, decision);
            let mut bytes = Vec::new();

            write_frame(&mut bytes, &frame).expect("write reply");

            let decoded = read_frame::<WorkerInputFrame<()>>(&mut bytes.as_slice())
                .expect("read reply")
                .expect("reply frame");

            assert!(matches!(
                decoded,
                WorkerInputFrame::HostReply {
                    request_id: 9,
                    call_id: 41,
                    decision: decoded,
                    ..
                } if decoded == decision
            ));
        }
    }

    #[test]
    fn decisions_have_a_fixed_wire_shape() {
        assert_eq!(
            json!(HostDecision::Accepted),
            json!({"outcome": "accepted"})
        );
        assert_eq!(
            json!(HostDecision::Deferred {
                reason: HostDeferral::TimedOut
            }),
            json!({"outcome": "deferred", "reason": "timed_out"})
        );
        assert_eq!(
            json!(HostDecision::Refused {
                reason: HostRefusal::StaleIdentity
            }),
            json!({"outcome": "refused", "reason": "stale_identity"})
        );
        assert_eq!(
            json!(HostDecision::Status(HostStatusFacts {
                phase: HostPhase::Running,
                admits_work: true,
                queued: 3,
                workers: HostWorkerCounts {
                    idle: 2,
                    leased: 1,
                    ..HostWorkerCounts::default()
                },
                background_failures: 0,
            })),
            json!({
                "outcome": "status",
                "phase": "running",
                "admits_work": true,
                "queued": 3,
                "workers": {
                    "starting": 0,
                    "idle": 2,
                    "leased": 1,
                    "draining": 0,
                    "stopping": 0,
                    "unavailable": 0,
                    "dead": 0,
                },
                "background_failures": 0,
            })
        );
    }

    /// Status facts describe the host's shape, never a process: no pid,
    /// generation, slot, or cursor may appear on the wire.
    #[test]
    fn status_facts_carry_no_worker_identity() {
        let encoded = json!(maximum_status());
        let mut keys: Vec<&str> = encoded
            .as_object()
            .expect("status facts are an object")
            .keys()
            .map(String::as_str)
            .collect();

        keys.sort_unstable();

        assert_eq!(
            keys,
            [
                "admits_work",
                "background_failures",
                "phase",
                "queued",
                "workers"
            ]
        );
    }

    #[test]
    fn unknown_reasons_and_outcomes_do_not_decode() {
        assert!(
            serde_json::from_value::<HostDecision>(json!({"outcome": "maybe"})).is_err(),
            "an outcome outside the closed set must not decode"
        );
        assert!(
            serde_json::from_value::<HostDecision>(
                json!({"outcome": "refused", "reason": "because"})
            )
            .is_err(),
            "a refusal outside the closed set must not decode"
        );
        assert!(
            serde_json::from_value::<HostDecision>(
                json!({"outcome": "deferred", "reason": "stale_identity"})
            )
            .is_err(),
            "a refusal reason must not decode as a deferral"
        );
    }

    #[test]
    fn the_call_id_ceiling_is_forty_eight_bits() {
        assert_eq!(MAX_HOST_CALL_ID, 0xFFFF_FFFF_FFFF);

        const { assert!(MAX_HOST_CALL_ID < (1 << 53)) };
    }

    /// Both frames hold only fixed-width fields, so the worst case is a
    /// constant. The limits must hold it with room to spare.
    #[test]
    fn the_worst_case_frames_fit_their_limits() {
        let request = KINDS.map(|request| WorkerResponseFrame::HostRequest {
            request_id: u64::MAX,
            identity: maximum_identity(),
            call_id: MAX_HOST_CALL_ID,
            request,
        });
        let longest_request = request
            .iter()
            .map(|frame| serde_json::to_vec(frame).expect("encode request").len())
            .max()
            .expect("kinds");

        assert!(
            longest_request * 2 <= HOST_REQUEST_FRAME_LIMIT,
            "worst-case host request is {longest_request} bytes against a limit of {HOST_REQUEST_FRAME_LIMIT}"
        );

        let longest_reply = every_decision()
            .into_iter()
            .map(|decision| {
                let frame = WorkerInputFrame::<()>::host_reply(
                    u64::MAX,
                    maximum_identity(),
                    MAX_HOST_CALL_ID,
                    decision,
                );

                serde_json::to_vec(&frame).expect("encode reply").len()
            })
            .max()
            .expect("decisions");

        assert!(
            longest_reply * 2 <= HOST_REPLY_FRAME_LIMIT,
            "worst-case host reply is {longest_reply} bytes against a limit of {HOST_REPLY_FRAME_LIMIT}"
        );
    }

    #[test]
    fn the_size_validators_accept_every_maximum_frame() {
        for request in KINDS {
            assert!(
                validate_host_request_frame_size(
                    u64::MAX,
                    maximum_identity(),
                    MAX_HOST_CALL_ID,
                    request,
                )
                .is_ok()
            );
        }
        for decision in every_decision() {
            assert!(
                validate_host_reply_frame_size(
                    u64::MAX,
                    maximum_identity(),
                    MAX_HOST_CALL_ID,
                    decision,
                )
                .is_ok()
            );
        }
    }

    /// The validators report the exact encoded length and refuse one byte over.
    #[test]
    fn the_size_gate_refuses_one_byte_over_the_bound() {
        let request = WorkerResponseFrame::HostRequest {
            request_id: 1,
            identity: identity(),
            call_id: 1,
            request: HostRequestKind::Status,
        };
        let length = serde_json::to_vec(&request).expect("encode request").len();

        assert!(validate_frame_size_with_limit(&request, length).is_ok());
        assert!(matches!(
            validate_frame_size_with_limit(&request, length - 1),
            Err(ProtocolError::FrameTooLarge { length: actual, limit })
                if actual == length && limit == length - 1
        ));

        let reply = WorkerInputFrame::<()>::host_reply(
            1,
            identity(),
            1,
            HostDecision::Status(maximum_status()),
        );
        let length = serde_json::to_vec(&reply).expect("encode reply").len();

        assert!(validate_frame_size_with_limit(&reply, length).is_ok());
        assert!(matches!(
            validate_frame_size_with_limit(&reply, length - 1),
            Err(ProtocolError::FrameTooLarge { length: actual, limit })
                if actual == length && limit == length - 1
        ));
    }
}
