//! Condition 5, and the round-trip ceiling for condition 1: 1,000 iterations
//! with descriptor and thread counts read from outside the worker.
//!
//! Two shapes, because they answer different things:
//!
//! - 1,000 requests, one native call each: does a full request lifecycle
//!   around a host round trip leak a descriptor or a thread?
//! - one request, 1,000 native calls: what does the round trip alone cost?

mod support;

use std::time::Duration;

use host_request_transport_spike::census::census;
use support::{SpikeHost, call_id, note, one_call, percentile};

const ITERATIONS: usize = 1_000;
const WARMUP: usize = 20;

/// Stated ceiling for one round trip at the 99th percentile, host reply
/// written the instant the request frame is read.
const ROUND_TRIP_P99_CEILING: Duration = Duration::from_millis(20);

fn reply_at_once(
    host: &mut SpikeHost,
    request_id: u64,
    _: &support::Arrival,
    frame: &host_request_transport_spike::frames::SpikeWorkerFrame,
) {
    host.send_reply(request_id, call_id(frame), "ok");
}

fn summarize(label: &str, mut micros: Vec<u64>) -> u64 {
    micros.sort_unstable();

    let p99 = percentile(&micros, 99, 100);

    note(&format!(
        "{label}: n={} min={} p50={} p99={p99} max={} (us)",
        micros.len(),
        micros[0],
        percentile(&micros, 1, 2),
        micros[micros.len() - 1],
    ));

    p99
}

#[test]
fn one_thousand_requests_do_not_grow_descriptors_or_threads() {
    let mut host = SpikeHost::spawn();

    for _ in 0..WARMUP {
        host.run(&one_call("ping", 5_000), None, reply_at_once);
    }

    let worker_before = census(host.pid()).expect("worker census");
    let harness_before = census(std::process::id()).expect("harness census");
    let mut waited = Vec::with_capacity(ITERATIONS);
    let mut peak_descriptors = worker_before.descriptors;
    let mut peak_threads = worker_before.threads;

    for iteration in 0..ITERATIONS {
        let run = host.run(&one_call("ping", 5_000), None, reply_at_once);

        assert_eq!(run.observed()["outcome"], "reply", "iteration {iteration}");

        waited.push(run.observed()["waited_ns"].as_u64().expect("waited_ns") / 1_000);

        if iteration % 50 == 0 {
            let sample = census(host.pid()).expect("worker census");

            peak_descriptors = peak_descriptors.max(sample.descriptors);
            peak_threads = peak_threads.max(sample.threads);
        }
    }

    let worker_after = census(host.pid()).expect("worker census");
    let harness_after = census(std::process::id()).expect("harness census");

    note(&format!(
        "worker  descriptors {} -> {} (peak sampled {peak_descriptors}), threads {} -> {} (peak sampled {peak_threads})",
        worker_before.descriptors,
        worker_after.descriptors,
        worker_before.threads,
        worker_after.threads
    ));
    note(&format!(
        "harness descriptors {} -> {}, threads {} -> {}",
        harness_before.descriptors,
        harness_after.descriptors,
        harness_before.threads,
        harness_after.threads
    ));

    let p99 = summarize("1000 requests x 1 call, native-side round trip", waited);

    assert_eq!(worker_after.descriptors, worker_before.descriptors);
    assert_eq!(worker_after.threads, worker_before.threads);
    assert_eq!(peak_descriptors, worker_before.descriptors);
    assert_eq!(peak_threads, worker_before.threads);
    assert_eq!(harness_after.descriptors, harness_before.descriptors);
    assert!(Duration::from_micros(p99) < ROUND_TRIP_P99_CEILING);
}

#[test]
fn one_thousand_calls_in_one_request_have_a_bounded_round_trip() {
    let mut host = SpikeHost::spawn();
    let script = "<?php $w = []; \
        for ($i = 0; $i < 1000; $i++) { $r = spike_host_request('ping', 5000); $w[] = $r['waited_ns']; } \
        file_put_contents(__DIR__ . '/{obs}', json_encode($w)); echo 'done';";

    host.run(script, None, reply_at_once);

    let before = census(host.pid()).expect("worker census");
    let run = host.run(script, None, reply_at_once);
    let after = census(host.pid()).expect("worker census");
    let waits: Vec<u64> = run
        .observed()
        .as_array()
        .expect("an array of waits")
        .iter()
        .map(|value| value.as_u64().expect("wait") / 1_000)
        .collect();

    assert_eq!(waits.len(), ITERATIONS);
    run.validate_sequence(host.identity).expect("frame order");

    let p99 = summarize("1 request x 1000 calls, native-side round trip", waits);

    note(&format!(
        "worker  descriptors {} -> {}, threads {} -> {} across the 1000-call request",
        before.descriptors, after.descriptors, before.threads, after.threads
    ));

    assert_eq!(after.descriptors, before.descriptors);
    assert_eq!(after.threads, before.threads);
    assert!(Duration::from_micros(p99) < ROUND_TRIP_P99_CEILING);
}
