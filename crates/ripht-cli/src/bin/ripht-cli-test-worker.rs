use std::io::Write;
use std::num::NonZeroU32;
use std::path::Path;
use std::time::Duration;

use ripht_php_protocol::{
    PROTOCOL_VERSION, PhpRequestFrame, WorkerExecutionReport, WorkerIdentity, WorkerInit,
    WorkerInputFrame, WorkerReady, WorkerResponseFrame, WorkerRuntimeIdentity, read_frame,
    write_frame,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some("--worker") {
        return Err("CLI test worker runs only in --worker mode".into());
    }

    let mut input = std::io::stdin().lock();
    let mut output = std::io::stdout().lock();
    let init: WorkerInit<serde_json::Value> = read_frame(&mut input)?.ok_or("missing init")?;
    let pid = NonZeroU32::new(std::process::id()).ok_or("zero pid")?;
    let identity = WorkerIdentity::new(init.slot_id, init.generation, pid);
    let runtime = WorkerRuntimeIdentity::try_new(
        std::env::var("RIPHT_SMOKE_RUNTIME_FINGERPRINT")
            .unwrap_or_else(|_| String::from("fixture:smoke")),
        std::env::var("RIPHT_SMOKE_RUNTIME_PHP_VERSION").unwrap_or_else(|_| String::from("smoke")),
        Vec::new(),
    )?;

    write_frame(
        &mut output,
        &WorkerReady {
            protocol: PROTOCOL_VERSION,
            identity,
            runtime,
            extensions: String::new(),
        },
    )?;

    while let Some(frame) = read_frame::<WorkerInputFrame<PhpRequestFrame>>(&mut input)? {
        let (request_id, payload) = match frame {
            WorkerInputFrame::Configure {
                generation,
                include,
                exclude,
                ..
            } => {
                record_trace_selection(generation, &include, &exclude)?;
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
                headers: vec![("content-type".to_string(), "text/plain".to_string())],
                shutdown: None,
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
                shutdown: None,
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
                shutdown: None,
            },
        )?;
        output.flush()?;
    }

    Ok(())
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
