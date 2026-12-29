use std::num::{NonZeroU32, NonZeroU64};

use http::{HeaderMap, Method, Version};
use ripht_php_protocol::{
    ConnectionMetadata, PHP_REQUEST_FRAME_VERSION, PROTOCOL_VERSION, PhpRequestFrame,
    PhpRequestParts, WorkerExecutionReport, WorkerIdentity, WorkerInputFrame, WorkerResponseFrame,
    read_frame, write_frame,
};

fn identity() -> WorkerIdentity {
    WorkerIdentity::new(
        3,
        NonZeroU64::new(7).expect("generation"),
        NonZeroU32::new(42).expect("pid"),
    )
}

#[test]
fn request_and_report_frames_round_trip_through_one_contract() {
    let request = WorkerInputFrame::request(11, identity(), None, "payload".to_string());
    let report = WorkerResponseFrame::RequestDone {
        request_id: 11,
        identity: identity(),
        report: WorkerExecutionReport::success(204),
    };
    let mut bytes = Vec::new();

    write_frame(&mut bytes, &request).expect("write request");
    write_frame(&mut bytes, &report).expect("write report");

    let mut input = bytes.as_slice();
    let decoded_request = read_frame::<WorkerInputFrame<String>>(&mut input)
        .expect("read request")
        .expect("request frame");
    let decoded_report = read_frame::<WorkerResponseFrame>(&mut input)
        .expect("read report")
        .expect("report frame");

    assert_eq!(decoded_request.request_id(), Some(11));
    assert_eq!(decoded_request.identity(), identity());
    assert_eq!(decoded_report.request_id(), Some(11));
    assert_eq!(decoded_report.identity(), identity());
    assert_eq!(decoded_report.kind(), "request_done");
}

#[test]
fn request_schema_is_versioned_and_validated() {
    let headers = HeaderMap::new();
    let frame = PhpRequestFrame::from_http_parts(PhpRequestParts {
        method: Method::GET,
        version: Version::HTTP_11,
        request_uri: "/index.php?name=ripht".to_string(),
        query_string: "name=ripht".to_string(),
        headers: &headers,
        body: Vec::new(),
        script_filename: "/srv/public/index.php".to_string(),
        script_name: "/index.php".to_string(),
        path_info: String::new(),
        document_root: "/srv/public".to_string(),
        authority: None,
        target_scheme: None,
        connection: Some(ConnectionMetadata::new(
            "127.0.0.1:40000".parse().expect("remote address"),
            "127.0.0.1:8080".parse().expect("local address"),
            false,
        )),
        development_server: None,
    })
    .expect("valid request frame");

    assert_eq!(frame.version(), PHP_REQUEST_FRAME_VERSION);
    assert_eq!(PROTOCOL_VERSION, 12);
    assert!(frame.ensure_valid().is_ok());
}
