use crate::protocol::{ProtocolError, WorkerIdentity, WorkerResponseFrame};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Valid response-frame sequence phase.
pub enum ResponsePhase {
    /// No response headers have arrived.
    AwaitingHead,
    /// Headers arrived and zero or more body frames may follow.
    Streaming,
    /// The HTTP response ended but worker cleanup is unfinished.
    ResponseEnded,
    /// The worker reported request cleanup complete.
    Complete,
}

#[derive(Debug)]
/// Validator for one leased worker response sequence.
pub struct ResponseSequence {
    request_id: u64,
    worker: WorkerIdentity,
    phase: ResponsePhase,
}

impl ResponseSequence {
    /// Starts validation for one request and exact worker generation.
    pub fn new(request_id: u64, worker: WorkerIdentity) -> Self {
        Self {
            request_id,
            worker,
            phase: ResponsePhase::AwaitingHead,
        }
    }

    /// Returns the last accepted sequence phase.
    pub fn phase(&self) -> ResponsePhase {
        self.phase
    }

    /// Validates and applies the next response frame.
    pub fn accept(&mut self, frame: &WorkerResponseFrame) -> Result<ResponsePhase, ProtocolError> {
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
            (ResponsePhase::AwaitingHead, WorkerResponseFrame::Head { .. }) => {
                ResponsePhase::Streaming
            }
            (ResponsePhase::Streaming, WorkerResponseFrame::Body { .. }) => {
                ResponsePhase::Streaming
            }
            (ResponsePhase::Streaming, WorkerResponseFrame::ResponseEnd { .. }) => {
                ResponsePhase::ResponseEnded
            }
            (ResponsePhase::ResponseEnded, WorkerResponseFrame::RequestDone { .. }) => {
                ResponsePhase::Complete
            }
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
    pub fn is_reusable(&self) -> bool {
        self.phase == ResponsePhase::Complete
    }
}

fn expected_frame(phase: ResponsePhase) -> &'static str {
    match phase {
        ResponsePhase::AwaitingHead => "head",
        ResponsePhase::Streaming => "body_or_response_end",
        ResponsePhase::ResponseEnded => "request_done",
        ResponsePhase::Complete => "no_more_frames",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
                shutdown: None,
            })
            .expect_err("request is not complete");

        assert!(matches!(error, ProtocolError::FrameOrder { .. }));
    }
}
