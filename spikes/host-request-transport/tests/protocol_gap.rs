//! What protocol v6 does today with a frame it does not know.
//!
//! These cases need no PHP. They pin the reason the spike layers its frames
//! through a demux instead of writing them straight onto the production
//! reader, and they are the evidence for what a protocol v7 has to add.

use std::num::{NonZeroU32, NonZeroU64};
use std::os::unix::net::UnixStream;
use std::thread;
use std::time::{Duration, Instant};

use host_request_transport_spike::frames::SpikeHostFrame;
use ripht_php_protocol::{
    ProtocolError, WorkerIdentity, WorkerInputFrame, WorkerResponseFrame, write_frame,
};
use ripht_php_worker::{WorkerInput, WorkerInputError};

fn identity() -> WorkerIdentity {
    WorkerIdentity::new(
        3,
        NonZeroU64::new(7).expect("generation"),
        NonZeroU32::new(42).expect("pid"),
    )
}

fn reply() -> SpikeHostFrame {
    SpikeHostFrame::HostReply {
        request_id: 11,
        identity: identity(),
        call_id: 1,
        decision: "ok".to_string(),
    }
}

#[test]
fn the_production_reader_refuses_a_host_reply_when_idle() {
    let (reader, mut writer) = UnixStream::pair().expect("stream pair");
    let input = WorkerInput::<String>::spawn(reader, identity()).expect("reader");

    write_frame(&mut writer, &reply()).expect("write the reply");

    let error = input
        .next_request()
        .expect_err("an unknown kind must end the reader");

    assert!(
        matches!(error, WorkerInputError::Protocol(ProtocolError::Json(_))),
        "unexpected error: {error:?}"
    );

    drop(writer);
    input.join().expect("join the reader");
}

#[test]
fn the_production_reader_cancels_the_active_request_on_a_host_reply() {
    let worker = identity();
    let (reader, mut writer) = UnixStream::pair().expect("stream pair");
    let input = WorkerInput::<String>::spawn(reader, worker).expect("reader");

    write_frame(
        &mut writer,
        &WorkerInputFrame::request(11, worker, None, "payload".to_string()),
    )
    .expect("write the request");

    let request = input
        .next_request()
        .expect("read the request")
        .expect("a request");

    write_frame(&mut writer, &reply()).expect("write the reply");

    let limit = Instant::now() + Duration::from_secs(1);

    while !request.control().is_cancelled() {
        assert!(Instant::now() < limit, "the request was never cancelled");
        thread::yield_now();
    }

    assert!(
        matches!(
            input.next_request().expect_err("the reader failed"),
            WorkerInputError::Protocol(ProtocolError::Json(_))
        ),
        "the failure must be a JSON refusal"
    );

    drop(writer);
    input.join().expect("join the reader");
}

#[test]
fn the_production_response_type_refuses_a_host_request() {
    let frame = serde_json::json!({
        "kind": "host_request",
        "request_id": 11,
        "identity": { "slot_id": 3, "generation": 7, "pid": 42 },
        "call_id": 1,
        "verb": "ping",
    });

    assert!(
        serde_json::from_value::<WorkerResponseFrame>(frame).is_err(),
        "protocol v6 has no worker-initiated frame kind"
    );
}
