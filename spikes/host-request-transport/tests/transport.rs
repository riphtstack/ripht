//! The seven PASS conditions from the roadmap item work order, one fixture each,
//! against a real worker process running the real PHP engine.
//!
//! Every case prints its measured numbers on stderr (run with `--nocapture`);
//! `VERDICT.txt` records them.

mod support;

use std::thread;
use std::time::Duration;

use host_request_transport_spike::frames::{SpikeWorkerFrame, WaitOutcome};
use ripht_php_protocol::{WorkerAbortReason, WorkerControlAction};
use support::{Seen, SpikeHost, call_id, note, one_call, percentile};

/// Stated ceiling for a control frame to end a blocked wait, measured from the
/// host's write to the arrival of the worker's `wait_ended` frame. A ceiling,
/// not an expectation: the measured maximum is far lower (see `VERDICT.txt`).
const CONTROL_CEILING: Duration = Duration::from_millis(50);
const TIMEOUT_SLACK: Duration = Duration::from_millis(50);

fn outcome_of(run: &support::Run) -> (WaitOutcome, u64) {
    match run.wait_ended().last().expect("a wait_ended frame").1 {
        SpikeWorkerFrame::WaitEnded {
            outcome, waited_ns, ..
        } => (*outcome, *waited_ns),
        SpikeWorkerFrame::HostRequest { .. } => unreachable!("filtered to wait_ended"),
    }
}

/// Conditions 1 and 2: a prompt reply returns, and the request's own frames
/// arrive in order with the private frames accepted between them.
#[test]
fn a_prompt_reply_returns_the_decision() {
    let mut host = SpikeHost::spawn();
    let run = host.run(
        &one_call("ping", 5_000),
        None,
        |host, request_id, _, frame| {
            host.send_reply(request_id, call_id(frame), "accepted");
        },
    );

    run.validate_sequence(host.identity).expect("frame order");

    let observed = run.observed();

    assert_eq!(observed["outcome"], "reply");
    assert_eq!(observed["decision"], "accepted");
    assert_eq!(outcome_of(&run).0, WaitOutcome::Reply);
    assert!(!run.report().aborted);
    assert!(run.report().php_success);
}

/// Condition 2, buffered response: the production frames, byte for byte,
/// are the ones a script with no native call produces.
#[test]
fn production_frames_match_a_run_without_the_native() {
    let mut host = SpikeHost::spawn();
    let baseline = host.run("<?php echo 'before|after';", None, |_, _, _, _| {});
    let with_native = host.run(
        "<?php echo 'before|'; spike_host_request('ping', 5000); echo 'after';",
        None,
        |host, request_id, _, frame| host.send_reply(request_id, call_id(frame), "ok"),
    );

    baseline
        .validate_sequence(host.identity)
        .expect("baseline order");
    with_native
        .validate_sequence(host.identity)
        .expect("native order");

    assert_eq!(baseline.production_json(), with_native.production_json());
    assert_eq!(
        with_native.kinds(),
        [
            "host_request",
            "wait_ended",
            "head",
            "body",
            "response_end",
            "request_done"
        ]
    );
}

/// Condition 2, streaming response: the private frames land between
/// production frames at frame boundaries, and the production frames are
/// unchanged.
#[test]
fn private_frames_interleave_between_streamed_production_frames() {
    let mut host = SpikeHost::spawn();
    let stream = |call: &str| {
        format!(
            "<?php header('Content-Type: text/event-stream'); \
             echo \"data: 1\\n\\n\"; flush(); {call} \
             echo \"data: 2\\n\\n\"; flush(); {call} \
             echo \"data: 3\\n\\n\";"
        )
    };
    let baseline = host.run(&stream(""), None, |_, _, _, _| {});
    let with_native = host.run(
        &stream("spike_host_request('ping', 5000);"),
        None,
        |host, request_id, _, frame| host.send_reply(request_id, call_id(frame), "ok"),
    );

    baseline
        .validate_sequence(host.identity)
        .expect("baseline order");
    with_native
        .validate_sequence(host.identity)
        .expect("native order");

    assert_eq!(baseline.production_json(), with_native.production_json());

    let kinds = with_native.kinds();
    let first_private = kinds
        .iter()
        .position(|kind| kind == "host_request")
        .expect("a host request");
    let last_production = kinds
        .iter()
        .rposition(|kind| kind == "response_end")
        .expect("a response end");

    assert!(
        first_private > 0 && first_private < last_production,
        "private frames must fall inside the response: {kinds:?}"
    );

    note(&format!("streamed frame order: {kinds:?}"));
}

/// Condition 1: a host that never answers ends the wait at the stated timeout,
/// and the worker is still usable afterwards.
#[test]
fn a_missing_reply_ends_at_the_stated_timeout() {
    let mut host = SpikeHost::spawn();
    let mut waits = Vec::new();

    for _ in 0..5 {
        let run = host.run(&one_call("ping", 250), None, |_, _, _, _| {});
        let (outcome, waited_ns) = outcome_of(&run);
        let waited = Duration::from_nanos(waited_ns);

        assert_eq!(outcome, WaitOutcome::Timeout);
        assert_eq!(run.observed()["outcome"], "timeout");
        assert!(
            waited >= Duration::from_millis(250)
                && waited <= Duration::from_millis(250) + TIMEOUT_SLACK,
            "waited {waited:?}"
        );
        assert!(!run.report().aborted, "a timeout is not a request abort");
        run.validate_sequence(host.identity).expect("frame order");

        waits.push(waited_ns / 1_000);
    }

    let after = host.run(
        &one_call("ping", 5_000),
        None,
        |host, request_id, _, frame| {
            host.send_reply(request_id, call_id(frame), "still-alive");
        },
    );

    assert_eq!(after.observed()["decision"], "still-alive");

    note(&format!(
        "250 ms timeout, measured wait (us) over 5 runs: {waits:?}"
    ));
}

/// Conditions 3 and 4: each control frame sent while the native is blocked
/// ends the wait with its own typed outcome, quickly, and the request finishes
/// through its normal abort path.
#[test]
fn control_frames_reach_a_blocked_native() {
    let mut host = SpikeHost::spawn();
    let cases = [
        (
            WorkerControlAction::HostAbort,
            WaitOutcome::HostAbort,
            "host_abort",
            WorkerAbortReason::HostAbort,
        ),
        (
            WorkerControlAction::ClientClosed,
            WaitOutcome::ClientClosed,
            "client_closed",
            WorkerAbortReason::ClientClosed,
        ),
        (
            WorkerControlAction::DeadlineExceeded,
            WaitOutcome::DeadlineExceeded,
            "deadline_exceeded",
            WorkerAbortReason::DeadlineExceeded,
        ),
    ];

    for (action, expected, spelling, abort_reason) in cases {
        let mut latencies = Vec::new();

        for _ in 0..20 {
            let mut sent = None;
            let run = host.run(&one_call("ping", 10_000), None, |host, request_id, _, _| {
                thread::sleep(Duration::from_millis(20));
                sent = Some(host.send_control(request_id, action));
            });
            let sent = sent.expect("the control frame was sent");
            let (ended, _) = run
                .wait_ended()
                .into_iter()
                .next()
                .map(|(arrival, frame)| (arrival.at, frame))
                .expect("a wait_ended frame");
            let latency = ended.duration_since(sent);

            assert_eq!(outcome_of(&run).0, expected);
            assert_eq!(
                run.observed()["outcome"],
                spelling,
                "PHP saw the wrong outcome"
            );
            if latencies.is_empty() {
                note(&format!(
                    "control {spelling}: frames {:?} report {:?}",
                    run.kinds(),
                    run.report()
                ));
            }

            match action {
                WorkerControlAction::HostAbort => assert!(run.report().aborted),
                WorkerControlAction::ClientClosed => assert!(run.report().client_closed),
                WorkerControlAction::DeadlineExceeded => assert!(run.report().timed_out),
            }
            run.validate_sequence(host.identity).expect("frame order");
            assert!(
                run.arrivals.iter().any(|arrival| matches!(
                    &arrival.seen,
                    Seen::Production(ripht_php_protocol::WorkerResponseFrame::ResponseAbort { reason, .. })
                        if *reason == abort_reason
                )),
                "{spelling}: the response must end through ResponseAbort({abort_reason:?})"
            );

            latencies.push(u64::try_from(latency.as_micros()).expect("latency fits"));
        }

        latencies.sort_unstable();

        let (p50, p99, max) = (
            percentile(&latencies, 1, 2),
            percentile(&latencies, 99, 100),
            *latencies.last().expect("samples"),
        );

        note(&format!(
            "control {spelling}: control-frame write to wait_ended arrival, 20 runs, us: p50={p50} p99={p99} max={max}"
        ));

        assert!(
            Duration::from_micros(max) < CONTROL_CEILING,
            "{spelling}: {max} us is past the ceiling"
        );
    }
}

/// Condition 4, deadline carried by the request itself: no control frame, the
/// worker-local deadline set from `deadline_remaining_ns` ends the wait.
#[test]
fn the_request_deadline_ends_the_wait() {
    let mut host = SpikeHost::spawn();
    let mut overshoot = Vec::new();

    for _ in 0..5 {
        let run = host.run(
            &one_call("ping", 10_000),
            Some(Duration::from_millis(300)),
            |_, _, _, _| {},
        );
        let (outcome, waited_ns) = outcome_of(&run);
        let waited = Duration::from_nanos(waited_ns);

        assert_eq!(outcome, WaitOutcome::DeadlineExceeded);
        assert_eq!(run.observed()["outcome"], "deadline_exceeded");
        assert!(run.report().timed_out);
        assert_eq!(
            run.report().abort_reason,
            Some(WorkerAbortReason::DeadlineExceeded)
        );
        assert!(
            waited <= Duration::from_millis(300) + CONTROL_CEILING,
            "waited {waited:?}"
        );

        overshoot.push(u64::try_from(run.sent_at.elapsed().as_micros()).expect("fits"));
    }

    note(&format!(
        "300 ms request deadline, request wall time (us): {overshoot:?}"
    ));
}

/// Condition 4, shutdown: the host closes stdin while the native is blocked.
#[test]
fn closing_stdin_ends_the_wait_and_the_request_completes() {
    let mut host = SpikeHost::spawn();
    let run = host.run(&one_call("ping", 10_000), None, |host, _, _, _| {
        thread::sleep(Duration::from_millis(20));
        host.close_stdin();
    });

    assert_eq!(outcome_of(&run).0, WaitOutcome::Shutdown);
    assert_eq!(run.observed()["outcome"], "shutdown");
    assert!(
        run.report().aborted,
        "the request completes through its abort path"
    );
    run.validate_sequence(host.identity).expect("frame order");

    let status = host
        .wait_exit(Duration::from_secs(10))
        .expect("the worker exits after stdin closes mid-request");

    note(&format!(
        "shutdown mid-wait: abort_reason={:?} worker exit={status:?}",
        run.report().abort_reason
    ));
}

/// Condition 7: a panic on the request path or the reply path becomes a
/// PHP-visible `panic` outcome, the request completes, and the next call on
/// the same worker is unaffected.
#[test]
fn panics_are_contained_and_do_not_leak_into_later_calls() {
    let mut host = SpikeHost::spawn();
    let reply_ok =
        |host: &mut SpikeHost, request_id: u64, _: &support::Arrival, frame: &SpikeWorkerFrame| {
            host.send_reply(request_id, call_id(frame), "ok");
        };

    for verb in ["panic_before_send", "panic_holding_lock"] {
        let run = host.run(&one_call(verb, 5_000), None, |_, _, _, _| {});

        assert_eq!(run.observed()["outcome"], "panic", "{verb}");
        assert!(run.report().php_success, "{verb}: PHP itself must finish");
        run.validate_sequence(host.identity).expect("frame order");

        let next = host.run(&one_call("ping", 5_000), None, reply_ok);

        assert_eq!(
            next.observed()["decision"],
            "ok",
            "{verb}: the next call must work"
        );
    }

    let mut stale_call = None;
    let panicked = host.run(
        &one_call("panic_after_send", 5_000),
        None,
        |_, _, _, frame| {
            stale_call = Some(call_id(frame));
        },
    );

    assert_eq!(panicked.observed()["outcome"], "panic");

    let stale = stale_call.expect("the request frame went out before the panic");
    let next = host.run(
        &one_call("ping", 5_000),
        None,
        |host, request_id, _, frame| {
            host.send_reply(request_id, stale, "STALE");
            host.send_reply(request_id, call_id(frame), "REAL");
        },
    );

    assert_eq!(
        next.observed()["decision"],
        "REAL",
        "a late reply for a call that panicked must not answer the next call"
    );

    let after_reply = host.run(&one_call("panic_after_reply", 5_000), None, reply_ok);

    assert_eq!(after_reply.observed()["outcome"], "panic");

    let last = host.run(&one_call("ping", 5_000), None, reply_ok);

    assert_eq!(last.observed()["decision"], "ok");
}

/// Condition 6: what the engine's occupancy looks like from another thread
/// while the native waits, against a control run where PHP userland (not a
/// native) is what is executing.
///
/// The outer entry only proves the engine is occupied. The inner entry is what
/// tells `InRipht` from `InPhp`: it is admitted from any thread in `InPhp` and
/// refused in `InRipht`.
#[test]
fn occupancy_during_the_wait_is_the_native_entry_and_nothing_else() {
    let mut host = SpikeHost::spawn();
    let waiting = host.run(
        &one_call("probe", 5_000),
        None,
        |host, request_id, _, frame| {
            thread::sleep(Duration::from_millis(150));
            host.send_reply(request_id, call_id(frame), "ok");
        },
    );
    let during_wait = waiting.observed()["probe"]
        .as_str()
        .expect("probe text")
        .to_string();
    let userland = host.run(
        "<?php spike_host_request('probe_php', 0); usleep(200000); \
         $r = spike_host_request('probe_answer', 0); \
         file_put_contents(__DIR__ . '/{obs}', json_encode($r)); echo 'done';",
        None,
        |_, _, _, _| {},
    );
    let during_php = userland.observed()["probe"]
        .as_str()
        .expect("probe text")
        .to_string();

    note(&format!("during the native's wait : {during_wait}"));
    note(&format!("during PHP userland      : {during_php}"));

    assert!(
        during_wait.starts_with("outer=wrong_thread;inner=refused;"),
        "{during_wait}"
    );
    assert!(
        during_php.starts_with("outer=wrong_thread;inner=admitted;"),
        "{during_php}"
    );

    let micros = |text: &str| -> u64 {
        text.rsplit("micros=")
            .next()
            .expect("micros")
            .parse()
            .expect("microseconds")
    };

    assert!(
        micros(&during_wait) < 50_000,
        "the refused thread was blocked: {during_wait}"
    );

    let after = host.run(
        &one_call("ping", 5_000),
        None,
        |host, request_id, _, frame| {
            host.send_reply(request_id, call_id(frame), "ok");
        },
    );

    assert_eq!(
        after.observed()["decision"],
        "ok",
        "the engine is usable again after the wait"
    );
}

/// A control signal that landed before the native was called ends the wait at
/// once: nothing waits for a tick, a reply, or the timeout.
#[test]
fn a_signal_that_arrived_before_the_call_ends_it_immediately() {
    let mut host = SpikeHost::spawn();
    let run = host.run_after_send(
        "<?php usleep(150000); $r = spike_host_request('ping', 10000); \
         file_put_contents(__DIR__ . '/{obs}', json_encode($r)); echo 'done';",
        None,
        |host, request_id| {
            host.send_control(request_id, WorkerControlAction::HostAbort);
        },
        |_, _, _, _| {},
    );
    let (outcome, waited_ns) = outcome_of(&run);

    assert_eq!(outcome, WaitOutcome::HostAbort);
    assert_eq!(run.observed()["outcome"], "host_abort");
    assert!(
        Duration::from_nanos(waited_ns) < Duration::from_millis(5),
        "waited {waited_ns} ns"
    );
}

/// Condition 7, reply path: a panic in the thread that receives replies ends a
/// blocked wait with a typed outcome instead of stranding the native.
#[test]
fn a_panic_in_the_reply_reader_ends_the_wait() {
    let mut host = SpikeHost::spawn();
    let run = host.run(&one_call("ping", 10_000), None, |host, _, _, _| {
        host.send_raw(
            &serde_json::json!({ "kind": host_request_transport_spike::mailbox::PANIC_KIND }),
        );
    });

    assert_eq!(outcome_of(&run).0, WaitOutcome::Shutdown);
    assert_eq!(run.observed()["outcome"], "shutdown");
    assert!(run.report().aborted);
    run.validate_sequence(host.identity).expect("frame order");
    assert!(
        host.wait_exit(Duration::from_secs(10)).is_some(),
        "the worker must exit"
    );
}

/// Not a PASS condition: what PHP's own `max_execution_time` does to a
/// request whose native waits past it. Recorded, not asserted, because the
/// answer belongs to the engine rather than to the transport.
#[test]
fn php_max_execution_time_during_a_long_wait_is_recorded() {
    let mut host = SpikeHost::spawn();
    let run = host.run(
        "<?php ini_set('max_execution_time', '1'); $r = spike_host_request('ping', 2500); \
         file_put_contents(__DIR__ . '/{obs}', json_encode($r)); echo 'done';",
        None,
        |_, _, _, _| {},
    );

    run.validate_sequence(host.identity).expect("frame order");

    note(&format!(
        "max_execution_time=1 with a 2.5 s wait: PHP finished its script={} frames={:?} report={:?} wait_ended={:?}",
        run.observed.exists(),
        run.kinds(),
        run.report(),
        run.wait_ended().first().map(|(_, frame)| frame)
    ));
}

/// Condition 2 under load: 300 streamed chunks, each followed by a native call,
/// leave the production frames byte-identical to the same script with no calls.
#[test]
fn three_hundred_interleaved_calls_leave_the_production_frames_unchanged() {
    let mut host = SpikeHost::spawn();
    let script = |call: &str| {
        format!(
            "<?php header('Content-Type: text/event-stream'); \
             for ($i = 0; $i < 300; $i++) {{ echo \"data: $i\\n\\n\"; flush(); {call} }}"
        )
    };
    let baseline = host.run(&script(""), None, |_, _, _, _| {});
    let with_native = host.run(
        &script("spike_host_request('ping', 5000);"),
        None,
        |host, request_id, _, frame| host.send_reply(request_id, call_id(frame), "ok"),
    );

    with_native
        .validate_sequence(host.identity)
        .expect("frame order");

    assert_eq!(baseline.production_json(), with_native.production_json());
    assert_eq!(
        with_native
            .arrivals
            .iter()
            .filter(|arrival| arrival.json["kind"] == "host_request")
            .count(),
        300
    );
}
