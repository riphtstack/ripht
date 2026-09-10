//! **`execute()` returns the descriptor table to its pre-request state.**
//!
//! It did not, until 2026-09-06. Every request opened three descriptors and
//! returned none — `dup(0)`, `dup(1)`, `dup(2)`, taken by
//! `php_stream_url_wrap_php` when `ripht_sapi_register_cli_file_handles` asks
//! for `php://stdin`, `php://stdout` and `php://stderr`, and never released
//! because all three were marked `PHP_STREAM_FLAG_NO_RSCR_DTOR_CLOSE`.
//!
//! That flag is copied from php-cli, where it is correct: under the `cli` SAPI
//! name the wrapper hands back `STDIN_FILENO`/`STDOUT_FILENO`/`STDERR_FILENO`
//! themselves, so closing the stream would close the process's own standard
//! streams. Under every other name — ours is `embed`, because Swoole requires
//! one of its four — the wrapper returns a `dup`, and the flag only prevents
//! that duplicate from ever being released.
//!
//! Invisible in a process that runs one script and exits, which is why it went
//! unnoticed. Fatal in a worker: three per request, linear, no plateau, a
//! 245,760-entry table gone in roughly 80,000 requests, and the failure
//! arriving as an `EMFILE` in unrelated code.
//!
//! **This file is a guard, not a measurement.** It fails against the pre-fix
//! behavior and it fails against an over-eager fix that closes a descriptor the
//! engine still owns — the second is the more dangerous direction, so the
//! process's own standard streams and a script's own open file are both checked
//! explicitly rather than assumed.

use std::collections::BTreeSet;
use std::path::PathBuf;

use ripht_php_sapi::prelude::*;

mod support;

/// Every descriptor this process holds right now.
///
/// The census must not pollute what it counts, and it does so in two ways if
/// written naively. `read_dir` opens its own descriptor, so the handle is
/// dropped before anything is confirmed. And any subprocess allocates and frees
/// descriptors of its own, which makes a later identity read report a different
/// file than the one counted — so nothing here spawns anything.
fn census() -> BTreeSet<i32> {
    let mut seen = Vec::new();

    if let Ok(entries) = std::fs::read_dir("/dev/fd") {
        for entry in entries.flatten() {
            if let Some(number) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<i32>().ok())
            {
                seen.push(number);
            }
        }
    }

    seen.into_iter()
        // SAFETY: querying flags on a descriptor number; an invalid one returns
        // -1 rather than doing anything.
        .filter(|fd| unsafe { libc::fcntl(*fd, libc::F_GETFD) } != -1)
        .collect()
}

fn script(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts")
        .join(name)
}

fn engine() -> RiphtSapi {
    RiphtSapi::try_instance().expect("engine failed to start")
}

/// The count is the whole point, so it is asserted at a scale where a leak
/// cannot hide in noise. Two hundred requests of a script that does nothing
/// would have shown 605 descriptors before the fix.
fn two_hundred_requests_leave_the_table_where_they_found_it() {
    let php = engine();
    let path = script("descriptor_plain.php");
    let booted = census();

    for round in 1..=200 {
        let request = CliRequest::new()
            .build(&path)
            .expect("build failed");
        let result = php
            .execute(request)
            .expect("execute failed");

        assert_eq!(result.status_code(), 200, "request {round} failed");
    }

    let after = census();

    println!("\n  booted {:?}\n  after  {:?}\n", booted, after);

    assert_eq!(
        after, booted,
        "200 requests moved the descriptor set. Before roadmap item this grew by \
         three per request, linearly, with no plateau."
    );
}

/// Every way a request can end, not only the way it ends when nothing goes
/// wrong. A reclamation that only runs on the happy path is a reclamation that
/// does not run.
fn every_ending_leaves_the_table_where_it_found_it() {
    let php = engine();
    let booted = census();

    // A fatal needs a limit it can actually reach; the default would take far
    // too long to exhaust.
    let endings: [(&str, &str); 5] = [
        ("descriptor_plain.php", "an ordinary request"),
        (
            "descriptor_closes_std.php",
            "a script that closes STDIN, STDOUT and STDERR",
        ),
        (
            "descriptor_own_file.php",
            "a script that leaves its own file open",
        ),
        ("descriptor_exit.php", "exit() with a non-zero status"),
        ("descriptor_fatal.php", "a fatal: memory exhausted"),
    ];

    for (name, what) in endings {
        let path = script(name);

        for _ in 0..20 {
            let request = CliRequest::new()
                .with_ini("memory_limit", "8M")
                .build(&path)
                .expect("build failed");
            let _ = php.execute(request);
        }

        let after = census();

        assert_eq!(
            after, booted,
            "20 requests of {what} ({name}) moved the descriptor set: \
             {booted:?} became {after:?}"
        );
    }
}

/// The dangerous direction.
///
/// Releasing the request's copies is only correct because they *are* copies. If
/// the wrapper ever stops duplicating — a SAPI name change is all it would take
/// — this same code would close the process's real standard streams, and the
/// symptom would be output silently vanishing rather than an error.
fn the_process_keeps_its_own_standard_streams() {
    let php = engine();
    let path = script("descriptor_closes_std.php");

    let request = CliRequest::new()
        .build(&path)
        .expect("build failed");
    let result = php
        .execute(request)
        .expect("execute failed");

    assert_eq!(result.body_string(), "closed");

    for (fd, name) in [(0, "stdin"), (1, "stdout"), (2, "stderr")] {
        // SAFETY: querying flags on a descriptor this process owns.
        let alive = unsafe { libc::fcntl(fd, libc::F_GETFD) } != -1;

        assert!(
            alive,
            "a script closing {name} closed the process's own {name}. The \
             request's streams are supposed to be duplicates."
        );
    }

    // And the engine still works afterwards, which is the part a descriptor
    // check alone would not catch.
    let request = CliRequest::new()
        .build(script("descriptor_plain.php"))
        .expect("build failed");
    let result = php
        .execute(request)
        .expect("execute failed");

    assert_eq!(
        result.body_string(),
        "plain",
        "the engine stopped producing output after a script closed its streams"
    );
}

/// Counts bytes and nothing else. Deliberately not the recording sink from
/// `sapi.rs`: the question here is whether the *sink* entry point restores the
/// table, and a sink that does more is a sink that could be doing the restoring.
#[derive(Default)]
struct CountingSink {
    bytes: usize,
    finished: bool,
}

impl ResponseSink for CountingSink {
    fn send_headers(
        &mut self,
        _status: u16,
        _headers: &[ResponseHeader],
    ) -> SinkResult {
        SinkResult::Continue
    }

    fn write(&mut self, bytes: &[u8]) -> SinkResult {
        self.bytes += bytes.len();
        SinkResult::Continue
    }

    fn flush(&mut self) -> SinkResult {
        SinkResult::Continue
    }

    fn finish(&mut self) -> SinkResult {
        self.finished = true;
        SinkResult::Continue
    }

    fn abort(&mut self, _reason: AbortReason) {}

    fn is_finished(&self) -> bool {
        self.finished
    }
}

/// The path the worker actually runs.
///
/// `ripht-php-worker` serves every request through
/// `execute_with_sink_and_options`, and each of the three public entry points
/// registers the standard streams separately. A guard that only exercises
/// `execute` would have proved the fix on the one path a long-lived worker
/// never takes.
fn the_sink_path_the_worker_uses_leaves_the_table_where_it_found_it() {
    let php = engine();
    let path = script("descriptor_plain.php");
    let booted = census();

    for round in 1..=200 {
        let request = WebRequest::get()
            .build(&path)
            .expect("build failed");
        let report = php
            .execute_with_sink(request, CountingSink::default())
            .expect("execute_with_sink failed");

        assert_eq!(report.status_code, 200, "request {round} failed");
    }

    let after = census();

    println!(
        "\n  sink path: booted {:?}\n             after  {:?}\n",
        booted, after
    );

    assert_eq!(
        after, booted,
        "200 requests through the worker's own entry point moved the \
         descriptor set"
    );
}

/// A script's own stream must live for the whole request and no longer. The
/// first half is what an over-eager reclamation would break, and it would break
/// it in the middle of user code.
fn a_scripts_own_file_is_usable_for_the_whole_request() {
    let php = engine();
    let request = CliRequest::new()
        .build(script("descriptor_own_file.php"))
        .expect("build failed");
    let result = php
        .execute(request)
        .expect("execute failed");

    assert_eq!(
        result.body_string(),
        "own-file-ok",
        "a script could not read back what it had just written to its own \
         open file"
    );
}

static CARRIER_CASES: &[support::Case] = &[
    (
        "two_hundred_requests_leave_the_table_where_they_found_it",
        two_hundred_requests_leave_the_table_where_they_found_it,
    ),
    (
        "every_ending_leaves_the_table_where_it_found_it",
        every_ending_leaves_the_table_where_it_found_it,
    ),
    (
        "the_process_keeps_its_own_standard_streams",
        the_process_keeps_its_own_standard_streams,
    ),
    (
        "the_sink_path_the_worker_uses_leaves_the_table_where_it_found_it",
        the_sink_path_the_worker_uses_leaves_the_table_where_it_found_it,
    ),
    (
        "a_scripts_own_file_is_usable_for_the_whole_request",
        a_scripts_own_file_is_usable_for_the_whole_request,
    ),
];

fn configure_engine() {
    RiphtSapi::configure(SapiConfig::new().sapi_name("embed"))
        .expect("carrier configuration must precede engine initialization");
}

#[test]
fn descriptor_restoration_cases_run_on_one_carrier() {
    support::run_on_carrier(
        "descriptor-restoration",
        CARRIER_CASES,
        5,
        configure_engine,
    );
}
