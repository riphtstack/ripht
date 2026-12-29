use std::num::{NonZeroU32, NonZeroU64};

use ripht_host::{
    HostFact, PhpAbortReason, PhpExecutionMessage, PhpExecutionReport, PhpMessageLevel, PhpTrace,
    PhpTraceNode, RequestCompletion, RequestId, RequestOutcome, RequestRoute, RequestTrace,
    ShutdownPhase, WorkerIdentity, WorkerState, WorkerStatus, WorkerStopReason,
};
use serde_json::json;
use static_assertions::assert_impl_all;

assert_impl_all!(RequestCompletion: Clone, Send, Sync);
assert_impl_all!(RequestTrace: Clone, Send, Sync);
assert_impl_all!(WorkerStatus: Clone, Send, Sync);
assert_impl_all!(WorkerIdentity: Copy, Send, Sync);

#[test]
fn request_identity_rejects_zero_and_serializes_as_an_integer() {
    assert!(RequestId::new(0).is_none());

    let request_id = RequestId::new(41).expect("nonzero request id");
    assert_eq!(request_id.get(), 41);
    assert_eq!(
        serde_json::to_value(request_id).expect("serialize"),
        json!(41)
    );
    assert!(serde_json::from_value::<RequestId>(json!(0)).is_err());
}

#[test]
fn completed_request_is_owned_and_round_trips_without_authority() {
    let value = json!({
        "request_id": 7,
        "method": "POST",
        "path": "/orders",
        "route": "front_controller",
        "status_code": 202,
        "duration_ns": 5_000,
        "response_bytes": 18,
        "client_closed": false,
        "outcome": "completed",
        "php": {
            "status_code": 202,
            "exit_status": 0,
            "succeeded": true,
            "finalized_early": false,
            "aborted": false,
            "client_closed": false,
            "timed_out": false,
            "post_finish_duration_ns": null,
            "abort_reason": null,
            "messages": [{"level": "Info", "message": "accepted"}],
            "messages_left_out": 0
        }
    });

    let completion: RequestCompletion =
        serde_json::from_value(value.clone()).expect("deserialize completion");

    assert_eq!(completion.request_id.get(), 7);
    assert_eq!(completion.route, RequestRoute::FrontController);
    assert_eq!(completion.outcome, RequestOutcome::Completed);
    assert_eq!(
        completion.php.as_ref().expect("PHP report").messages.len(),
        1
    );
    assert_eq!(serde_json::to_value(completion).expect("serialize"), value);
}

#[test]
fn request_trace_reuses_the_owned_php_trace() {
    let trace = RequestTrace::new(
        RequestId::new(9).expect("request id"),
        PhpTrace::new(
            vec!["App\\Controller::index".to_string()],
            vec![PhpTraceNode::new(None, 0, 0, 4, 31)],
            0,
            1_765_000_000_000_000_000,
        ),
    );

    let encoded = serde_json::to_vec(&trace).expect("serialize trace");
    let decoded: RequestTrace = serde_json::from_slice(&encoded).expect("deserialize trace");

    assert_eq!(decoded, trace);
    assert_eq!(
        decoded.trace.name_of(&decoded.trace.nodes[0]),
        "App\\Controller::index"
    );
}

#[test]
fn worker_and_lifecycle_facts_preserve_exact_identity() {
    let identity = WorkerIdentity::new(
        3,
        NonZeroU64::new(5).expect("generation"),
        NonZeroU32::new(701).expect("pid"),
    );
    let status_value = json!({
        "slot_id": 3,
        "generation": 5,
        "pid": 701,
        "state": "idle",
        "request_count": 12,
        "last_request_id": 9,
        "children_ready_at_start": 2
    });
    let status: WorkerStatus =
        serde_json::from_value(status_value.clone()).expect("deserialize worker status");

    assert_eq!(identity.slot_id(), status.slot_id);
    assert_eq!(identity.generation(), status.generation);
    assert_eq!(identity.pid().get(), status.pid.expect("live pid"));
    assert_eq!(status.state.as_str(), "idle");
    assert_eq!(
        serde_json::to_value(status).expect("serialize"),
        status_value
    );
    assert_eq!(
        serde_json::to_value(HostFact::WorkerExited {
            identity,
            reason: Some(WorkerStopReason::MemoryLimit {
                rss_bytes: 2048,
                limit_bytes: 1024,
            }),
        })
        .expect("exit fact")["fact"]["reason"],
        json!({ "memory_limit": { "rss_bytes": 2048, "limit_bytes": 1024 } })
    );
    assert_eq!(
        serde_json::to_value(ShutdownPhase::Draining).expect("phase"),
        json!("draining")
    );
}

#[test]
fn enum_serializers_reject_unknown_future_values() {
    assert!(serde_json::from_value::<RequestRoute>(json!("cgi")).is_err());
    assert!(serde_json::from_value::<RequestOutcome>(json!("retried")).is_err());
    assert!(serde_json::from_value::<WorkerState>(json!("paused")).is_err());
}

#[test]
fn php_host_report_remains_an_owned_cross_process_projection() {
    let report = PhpExecutionReport {
        status_code: 503,
        exit_status: 1,
        succeeded: false,
        finalized_early: true,
        aborted: true,
        client_closed: false,
        timed_out: false,
        post_finish_duration_ns: Some(17),
        abort_reason: Some(PhpAbortReason::SinkFailure),
        messages: vec![PhpExecutionMessage {
            level: PhpMessageLevel::Error,
            message: "write failed".to_string(),
        }],
        messages_left_out: 3,
    };

    let encoded = serde_json::to_vec(&report).expect("serialize report");
    let decoded: PhpExecutionReport = serde_json::from_slice(&encoded).expect("deserialize report");

    assert_eq!(decoded, report);
}

#[cfg(unix)]
#[test]
fn managed_child_terminal_facts_are_owned_values() {
    use ripht_host::managed_service::{Exit, Outcome, Readiness};

    assert_eq!(
        serde_json::to_value(Readiness::Ready).expect("readiness"),
        json!({"kind": "ready"})
    );
    let outcome = Outcome::Exited {
        exit: Exit {
            code: Some(12),
            signal: None,
        },
    };
    let encoded = serde_json::to_vec(&outcome).expect("serialize outcome");
    let decoded: Outcome = serde_json::from_slice(&encoded).expect("deserialize outcome");

    assert_eq!(decoded, outcome);
}
