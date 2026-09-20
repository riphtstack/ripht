//! Worker response-frame sequence validation.
//!
//! [`ResponseSequence`] enforces per-request frame ordering
//! (head → body/flush → response end or abort → at most one trace → request
//! done) and exact request and worker identity on every frame. A host request
//! is never part of that ordering: this host does not answer them, so the
//! sequence refuses one at every phase.

use ripht_php_protocol::{ProtocolError, WorkerIdentity, WorkerResponseFrame};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Valid response-frame sequence phase.
pub(crate) enum ResponsePhase {
    /// No response headers have arrived.
    AwaitingHead,
    /// Headers arrived and zero or more body frames may follow.
    Streaming,
    /// The HTTP response ended but worker cleanup is unfinished.
    ResponseEnded,
    /// Response delivery aborted but worker cleanup is unfinished.
    ResponseAborted,
    /// The worker reported request cleanup complete.
    Complete,
}

#[derive(Debug)]
/// Validator for one leased worker response sequence.
pub(crate) struct ResponseSequence {
    request_id: u64,
    worker: WorkerIdentity,
    phase: ResponsePhase,
    /// Whether this request has already delivered its call tree.
    ///
    /// A trace does not move the phase, so the phase alone cannot say how many
    /// have arrived. A worker emits at most one — the tree is written from a
    /// single `if let` after the response is terminal — and without this the
    /// arm below would be self-looping, leaving a worker free to hold its lease
    /// open with traces until the request deadline, long after the client has
    /// the response.
    traced: bool,
    trace_refused: bool,
}

impl ResponseSequence {
    /// Starts validation for one request and exact worker generation.
    pub(crate) fn new(request_id: u64, worker: WorkerIdentity) -> Self {
        Self {
            request_id,
            worker,
            phase: ResponsePhase::AwaitingHead,
            traced: false,
            trace_refused: false,
        }
    }

    /// Validates and applies the next response frame, returning the phase it
    /// leaves the sequence in.
    ///
    /// A trace or trace-selection refusal returns the phase unchanged; every
    /// other accepted frame advances it. A host request is never accepted.
    ///
    /// # Errors
    ///
    /// - [`ProtocolError::RequestIdentity`] — the frame belongs to a
    ///   different request.
    /// - [`ProtocolError::WorkerIdentity`] — the frame came from a different
    ///   worker generation.
    /// - [`ProtocolError::FrameOrder`] — the frame kind is not valid at the
    ///   current sequence phase.
    /// - [`ProtocolError::UnsupportedFrame`] — the frame is a host request,
    ///   which this host does not answer.
    pub(crate) fn accept(
        &mut self,
        frame: &WorkerResponseFrame,
    ) -> Result<ResponsePhase, ProtocolError> {
        if frame.request_id() != self.request_id {
            return Err(ProtocolError::RequestIdentity {
                expected: self.request_id,
                actual: frame.request_id(),
            });
        }

        if frame.identity() != self.worker {
            return Err(ProtocolError::WorkerIdentity {
                expected: self.worker,
                actual: frame.identity(),
            });
        }

        self.phase = match (self.phase, frame) {
            // Refused at every phase, and before any phase-specific arm: a
            // worker that sends one is blocked waiting for a reply this host
            // never writes, so the typed error retires it rather than leaving
            // the request to run out its deadline.
            (_, WorkerResponseFrame::HostRequest { .. }) => {
                return Err(ProtocolError::UnsupportedFrame { kind: frame.kind() });
            }
            (ResponsePhase::AwaitingHead, WorkerResponseFrame::TraceSelectionRefused { .. })
                if !self.trace_refused =>
            {
                self.trace_refused = true;
                ResponsePhase::AwaitingHead
            }
            (ResponsePhase::AwaitingHead, WorkerResponseFrame::Head { .. }) => {
                ResponsePhase::Streaming
            }
            (ResponsePhase::Streaming, WorkerResponseFrame::Body { .. }) => {
                ResponsePhase::Streaming
            }
            (ResponsePhase::Streaming, WorkerResponseFrame::Flush { .. }) => {
                ResponsePhase::Streaming
            }
            (ResponsePhase::Streaming, WorkerResponseFrame::ResponseEnd { .. }) => {
                ResponsePhase::ResponseEnded
            }
            (
                ResponsePhase::AwaitingHead | ResponsePhase::Streaming,
                WorkerResponseFrame::ResponseAbort { .. },
            ) => ResponsePhase::ResponseAborted,
            // A trace arrives after the response is terminal and before cleanup
            // is reported, so it neither advances nor rewinds the sequence. Both
            // terminal phases accept one, because the worker emits the tree
            // whenever the response is `finished` *or* `aborted`; accepting it
            // only after `ResponseEnd` would reject every aborted traced
            // request. A second one is refused — see `traced`.
            (
                phase @ (ResponsePhase::ResponseEnded | ResponsePhase::ResponseAborted),
                WorkerResponseFrame::Trace { .. },
            ) if !self.traced => {
                self.traced = true;
                phase
            }
            (
                ResponsePhase::ResponseEnded | ResponsePhase::ResponseAborted,
                WorkerResponseFrame::RequestDone { .. },
            ) => ResponsePhase::Complete,
            (phase, frame) => {
                return Err(ProtocolError::FrameOrder {
                    expected: expected_frame(phase),
                    actual: frame.kind(),
                });
            }
        };

        Ok(self.phase)
    }

    /// Reports whether the worker completed post-response cleanup and is reusable.
    pub(crate) fn is_reusable(&self) -> bool {
        self.phase == ResponsePhase::Complete
    }
}

fn expected_frame(phase: ResponsePhase) -> &'static str {
    match phase {
        ResponsePhase::AwaitingHead => "trace_selection_refused_or_head",
        ResponsePhase::Streaming => "body_flush_response_end_or_abort",
        ResponsePhase::ResponseEnded | ResponsePhase::ResponseAborted => "trace_or_request_done",
        ResponsePhase::Complete => "no_more_frames",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ripht_php_protocol::{
        HostRequestKind, TraceSelectionRefusal, WireTraceNode, WorkerExecutionReport,
    };
    use std::num::{NonZeroU32, NonZeroU64};

    fn identity() -> WorkerIdentity {
        WorkerIdentity::new(
            0,
            NonZeroU64::new(1).expect("generation"),
            NonZeroU32::new(42).expect("pid"),
        )
    }

    fn head(request_id: u64) -> WorkerResponseFrame {
        WorkerResponseFrame::Head {
            request_id,
            identity: identity(),
            status: 200,
            headers: Vec::new(),
            shutdown: None,
        }
    }

    fn trace_refusal(request_id: u64) -> WorkerResponseFrame {
        WorkerResponseFrame::TraceSelectionRefused {
            request_id,
            identity: identity(),
            generation: 3,
            refusal: TraceSelectionRefusal::ObserverNotRegistered,
        }
    }

    fn host_request(request_id: u64) -> WorkerResponseFrame {
        WorkerResponseFrame::HostRequest {
            request_id,
            identity: identity(),
            call_id: 1,
            request: HostRequestKind::Status,
        }
    }

    /// One sequence per phase, each driven there by legal frames. The refusal
    /// must not move the sequence.
    #[test]
    fn a_host_request_is_refused_at_every_phase_and_leaves_the_phase_alone() {
        let end = WorkerResponseFrame::ResponseEnd {
            request_id: 7,
            identity: identity(),
            shutdown: None,
        };
        let done = WorkerResponseFrame::RequestDone {
            request_id: 7,
            identity: identity(),
            report: WorkerExecutionReport::success(200),
            shutdown: None,
        };
        let abort = WorkerResponseFrame::ResponseAbort {
            request_id: 7,
            identity: identity(),
            reason: ripht_php_protocol::WorkerAbortReason::HostAbort,
        };
        let phases: [(ResponsePhase, &[&WorkerResponseFrame]); 5] = [
            (ResponsePhase::AwaitingHead, &[]),
            (ResponsePhase::Streaming, &[]),
            (ResponsePhase::ResponseEnded, &[&end]),
            (ResponsePhase::ResponseAborted, &[&abort]),
            (ResponsePhase::Complete, &[&end, &done]),
        ];
        let start = head(7);

        for (phase, frames) in phases {
            let mut sequence = ResponseSequence::new(7, identity());

            if phase != ResponsePhase::AwaitingHead {
                sequence.accept(&start).expect("response head");
            }
            for frame in frames {
                sequence.accept(frame).expect("legal frame");
            }
            assert_eq!(sequence.phase, phase);

            assert!(matches!(
                sequence.accept(&host_request(7)),
                Err(ProtocolError::UnsupportedFrame {
                    kind: "host_request"
                })
            ));
            assert_eq!(sequence.phase, phase, "a refused frame must not advance");
        }
    }

    /// Identity is checked before the frame kind, so a host request from the
    /// wrong request or generation reports the identity fault.
    #[test]
    fn a_host_request_for_another_request_reports_the_identity_fault() {
        let mut sequence = ResponseSequence::new(7, identity());

        assert!(matches!(
            sequence.accept(&host_request(8)),
            Err(ProtocolError::RequestIdentity {
                expected: 7,
                actual: 8
            })
        ));
    }

    #[test]
    fn one_trace_refusal_is_accepted_only_before_the_response_head() {
        let mut sequence = ResponseSequence::new(7, identity());

        assert_eq!(
            sequence.accept(&trace_refusal(7)).expect("typed refusal"),
            ResponsePhase::AwaitingHead
        );
        assert!(matches!(
            sequence.accept(&trace_refusal(7)),
            Err(ProtocolError::FrameOrder { .. })
        ));

        let mut after_head = ResponseSequence::new(7, identity());
        after_head.accept(&head(7)).expect("response head");
        assert!(matches!(
            after_head.accept(&trace_refusal(7)),
            Err(ProtocolError::FrameOrder { .. })
        ));
    }

    #[test]
    fn reuse_requires_response_end_then_request_done() {
        let mut sequence = ResponseSequence::new(7, identity());

        sequence.accept(&head(7)).expect("head");
        sequence
            .accept(&WorkerResponseFrame::ResponseEnd {
                request_id: 7,
                identity: identity(),
                shutdown: None,
            })
            .expect("response end");

        assert!(!sequence.is_reusable());

        sequence
            .accept(&WorkerResponseFrame::RequestDone {
                request_id: 7,
                identity: identity(),
                report: WorkerExecutionReport::success(200),
                shutdown: None,
            })
            .expect("request done");

        assert!(sequence.is_reusable());
    }

    #[test]
    fn sequence_rejects_wrong_request_and_worker() {
        let mut sequence = ResponseSequence::new(7, identity());

        assert!(matches!(
            sequence.accept(&head(8)),
            Err(ProtocolError::RequestIdentity { .. })
        ));

        let frame = WorkerResponseFrame::Head {
            request_id: 7,
            identity: WorkerIdentity::new(
                0,
                NonZeroU64::new(1).expect("generation"),
                NonZeroU32::new(99).expect("pid"),
            ),
            status: 200,
            headers: Vec::new(),
            shutdown: None,
        };

        assert!(matches!(
            sequence.accept(&frame),
            Err(ProtocolError::WorkerIdentity { .. })
        ));
    }

    #[test]
    fn sequence_rejects_request_done_before_response_end() {
        let mut sequence = ResponseSequence::new(7, identity());

        sequence.accept(&head(7)).expect("head");

        let error = sequence
            .accept(&WorkerResponseFrame::RequestDone {
                request_id: 7,
                identity: identity(),
                report: WorkerExecutionReport::success(200),
                shutdown: None,
            })
            .expect_err("request is not complete");

        assert!(matches!(error, ProtocolError::FrameOrder { .. }));
    }

    #[test]
    fn flush_is_streaming_only_and_preserves_sequence_phase() {
        let mut sequence = ResponseSequence::new(7, identity());
        let flush = WorkerResponseFrame::Flush {
            request_id: 7,
            identity: identity(),
        };

        assert!(matches!(
            sequence.accept(&flush),
            Err(ProtocolError::FrameOrder { .. })
        ));
        sequence.accept(&head(7)).expect("head");
        assert_eq!(
            sequence.accept(&flush).expect("flush"),
            ResponsePhase::Streaming
        );
    }

    #[test]
    fn response_abort_requires_request_done_before_reuse() {
        for after_head in [false, true] {
            let mut sequence = ResponseSequence::new(7, identity());

            if after_head {
                sequence.accept(&head(7)).expect("head");
            }

            assert_eq!(
                sequence
                    .accept(&WorkerResponseFrame::ResponseAbort {
                        request_id: 7,
                        identity: identity(),
                        reason: ripht_php_protocol::WorkerAbortReason::SinkFailure,
                    })
                    .expect("response abort"),
                ResponsePhase::ResponseAborted
            );
            assert!(!sequence.is_reusable());
            sequence
                .accept(&WorkerResponseFrame::RequestDone {
                    request_id: 7,
                    identity: identity(),
                    report: WorkerExecutionReport::success(500),
                    shutdown: None,
                })
                .expect("request done");
            assert!(sequence.is_reusable());
        }
    }

    fn trace(request_id: u64) -> WorkerResponseFrame {
        WorkerResponseFrame::Trace {
            request_id,
            identity: identity(),
            names: vec!["App\\Http\\Kernel::handle".to_string()],
            nodes: vec![WireTraceNode {
                parent: None,
                name: 0,
                elapsed_ns: 1_000,
                depth: 0,
            }],
            dropped: 0,
        }
    }

    /// A trace is legal only once, and only after the response is terminal.
    ///
    /// Three facts, in the order they constrain the arm: refused before the
    /// response ends, accepted after it without moving the phase, and refused a
    /// second time. Asserting only the middle one would pass against an arm
    /// that accepted a trace at any phase, including ahead of the head.
    #[test]
    fn one_trace_is_accepted_only_after_the_response_is_terminal() {
        for aborted in [false, true] {
            let mut sequence = ResponseSequence::new(7, identity());

            assert!(
                matches!(
                    sequence.accept(&trace(7)),
                    Err(ProtocolError::FrameOrder { .. })
                ),
                "a trace ahead of the head is out of sequence"
            );

            sequence.accept(&head(7)).expect("head");

            assert!(
                matches!(
                    sequence.accept(&trace(7)),
                    Err(ProtocolError::FrameOrder { .. })
                ),
                "a trace mid-response is out of sequence"
            );

            let terminal = if aborted {
                WorkerResponseFrame::ResponseAbort {
                    request_id: 7,
                    identity: identity(),
                    reason: ripht_php_protocol::WorkerAbortReason::ClientClosed,
                }
            } else {
                WorkerResponseFrame::ResponseEnd {
                    request_id: 7,
                    identity: identity(),
                    shutdown: None,
                }
            };
            let terminal_phase = sequence.accept(&terminal).expect("terminal frame");

            assert_eq!(
                sequence.accept(&trace(7)).expect("the request's call tree"),
                terminal_phase,
                "a trace must not move the phase"
            );
            assert!(!sequence.is_reusable(), "cleanup is still unreported");

            assert!(
                matches!(
                    sequence.accept(&trace(7)),
                    Err(ProtocolError::FrameOrder { .. })
                ),
                "a worker emits one call tree per request"
            );

            sequence
                .accept(&WorkerResponseFrame::RequestDone {
                    request_id: 7,
                    identity: identity(),
                    report: WorkerExecutionReport::success(200),
                    shutdown: None,
                })
                .expect("request done still follows");

            assert!(sequence.is_reusable());
        }
    }
}
