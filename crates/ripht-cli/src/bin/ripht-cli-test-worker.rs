//! Test-only worker stand-in used by `ripht-cli` integration tests to exercise
//! `ripht serve` and `ripht doctor` without running real PHP.
//!
//! Speaks the same worker protocol as a real worker: reads
//! [`ApplicationWorkerInit`], validates the named [`PhpBuild`], and reports the
//! same extension fingerprint that `ripht` registers. Special test URIs control
//! behavior: `/hang` sleeps 60 seconds, `/status-500` returns HTTP 500, and
//! `/status-mismatch` reports a mismatched completion status (`201` vs `200`).
//!
//! Runs only in `ProcessModel::Exec` mode (enabled in tests via
//! `RIPHT_TEST_EXEC_WORKERS`) and rejects template mode.

#[cfg(all(feature = "console", any(target_os = "linux", target_os = "macos")))]
#[path = "../console.rs"]
mod console;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "../engine.rs"]
mod engine;
#[cfg(all(feature = "console", any(target_os = "linux", target_os = "macos")))]
#[path = "../terminal_signals.rs"]
mod terminal_signals;

use std::io::Write;
use std::num::NonZeroU32;
use std::path::Path;
use std::time::Duration;

use ripht::PhpBuild;
use ripht::advanced::serve::ApplicationWorkerInit;
use ripht_php_protocol::{
    PROTOCOL_VERSION, PhpRequestFrame, WORKER_TEMPLATE_ENV, WorkerExecutionReport, WorkerIdentity,
    WorkerInit, WorkerInputFrame, WorkerReady, WorkerResponseFrame, WorkerRuntimeIdentity,
    read_frame, read_versioned_frame, write_frame, write_versioned_frame,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some("--worker") {
        return Err("CLI test worker runs only in --worker mode".into());
    }
    if std::env::var_os(WORKER_TEMPLATE_ENV).is_some() {
        return Err("CLI test worker runs only as an executed worker".into());
    }

    let mut input = std::io::stdin().lock();
    let mut output = std::io::stdout().lock();
    let init: WorkerInit<ApplicationWorkerInit> =
        read_versioned_frame(&mut input)?.ok_or("missing init")?;
    PhpBuild::open_in_worker(init.payload.runtime_root())?;
    let pid = NonZeroU32::new(std::process::id()).ok_or("zero pid")?;
    let identity = WorkerIdentity::new(init.slot_id, init.generation, pid);
    let runtime = WorkerRuntimeIdentity::try_new(
        std::env::var("RIPHT_SMOKE_RUNTIME_FINGERPRINT")
            .unwrap_or_else(|_| String::from("fixture:smoke")),
        std::env::var("RIPHT_SMOKE_RUNTIME_PHP_VERSION").unwrap_or_else(|_| String::from("smoke")),
        Vec::new(),
    )?;

    write_versioned_frame(
        &mut output,
        &WorkerReady {
            protocol: PROTOCOL_VERSION,
            identity,
            runtime,
            extension_fingerprint: extension_fingerprint()?,
        },
    )?;

    while let Some(frame) = read_frame::<WorkerInputFrame<PhpRequestFrame>>(&mut input)? {
        let (request_id, payload) = match frame {
            WorkerInputFrame::ConfigureTrace {
                revision,
                include,
                exclude,
                ..
            } => {
                record_trace_selection(revision, &include, &exclude)?;
                continue;
            }
            WorkerInputFrame::Request {
                request_id,
                payload,
                ..
            } => (request_id, payload),
            _ => continue,
        };
        let path = payload.request_uri();

        if path == "/hang" {
            std::thread::sleep(Duration::from_secs(60));
        }

        let status = if path == "/status-500" { 500 } else { 200 };
        write_frame(
            &mut output,
            &WorkerResponseFrame::Head {
                request_id,
                identity,
                status,
                headers: vec![("content-type".to_string(), b"text/plain".to_vec())],
            },
        )?;
        write_frame(
            &mut output,
            &WorkerResponseFrame::Body {
                request_id,
                identity,
                bytes: b"ok".to_vec(),
            },
        )?;
        write_frame(
            &mut output,
            &WorkerResponseFrame::ResponseEnd {
                request_id,
                identity,
            },
        )?;
        let report_status = if path == "/status-mismatch" {
            201
        } else {
            status
        };
        write_frame(
            &mut output,
            &WorkerResponseFrame::RequestDone {
                request_id,
                identity,
                report: WorkerExecutionReport::success(report_status),
            },
        )?;
        output.flush()?;
    }

    Ok(())
}

/// Computes the exact extension fingerprint that `ripht`'s own worker announces.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn extension_fingerprint() -> Result<String, Box<dyn std::error::Error>> {
    Ok(ripht::advanced::extension::worker_fingerprint(
        &engine::engine_extensions()?,
    ))
}

/// Returns an empty fingerprint on platforms where `ripht` links no extra
/// worker extensions.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn extension_fingerprint() -> Result<String, Box<dyn std::error::Error>> {
    Ok(String::new())
}

fn record_trace_selection(
    generation: u64,
    include: &[String],
    exclude: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(marker) = std::env::var_os("RIPHT_TEST_TRACE_CONFIG_MARKER") else {
        return Ok(());
    };
    let marker = Path::new(&marker);
    let record = serde_json::json!({
        "generation": generation,
        "include": include,
        "exclude": exclude,
    });
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(marker)?;

    serde_json::to_writer(&mut file, &record)?;
    file.write_all(b"\n")?;
    file.flush()?;

    Ok(())
}
