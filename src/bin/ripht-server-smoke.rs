use std::io::Write;
use std::num::NonZeroU32;

use ripht_server::{
    PROTOCOL_VERSION, PhpRequestFrame, WorkerIdentity, WorkerInit, WorkerReady, WorkerRequest,
    WorkerResponseFrame, read_frame, write_frame,
};
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
struct SmokeInit {
    application: String,
}

#[derive(Deserialize, Serialize)]
struct SmokeRequest {
    path: String,
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum SmokePayload {
    Path(SmokeRequest),
    Php(Box<PhpRequestFrame>),
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some("--worker") {
        return Err("smoke binary runs only in --worker mode".into());
    }
    let mode = args.next().unwrap_or_else(|| "normal".to_string());
    let marker = args.next();
    let mut spawn_count = 0;

    if let Some(marker) = marker.as_ref() {
        let mut output = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(marker)?;
        writeln!(output, "{}", std::process::id())?;
        spawn_count = std::fs::read_to_string(marker)?.lines().count();
    }

    if mode == "hang-ready" {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }

    if mode == "hang-replacement" && spawn_count > 1 {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }

    if mode == "truncated-ready" {
        let mut output = std::io::stdout().lock();
        output.write_all(&16_u32.to_be_bytes())?;
        output.write_all(b"{")?;
        output.flush()?;

        return Ok(());
    }

    let mut input = std::io::stdin().lock();
    let mut output = std::io::stdout().lock();
    let init: WorkerInit<SmokeInit> = read_frame(&mut input)?.ok_or("missing init")?;
    let _application = init.payload.application;
    let pid = NonZeroU32::new(std::process::id()).ok_or("zero pid")?;
    let ready_pid = if mode == "wrong-identity" {
        NonZeroU32::new(pid.get().saturating_add(1)).ok_or("zero wrong pid")?
    } else {
        pid
    };
    let identity = WorkerIdentity::new(init.slot_id, init.generation, pid);

    write_frame(
        &mut output,
        &WorkerReady {
            protocol: PROTOCOL_VERSION,
            identity: WorkerIdentity::new(init.slot_id, init.generation, ready_pid),
        },
    )?;

    if mode == "no-read-request" {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }

    if mode == "exit-once" && spawn_count == 1 {
        std::process::exit(42);
    }

    while let Some(request) = read_frame::<WorkerRequest<SmokePayload>>(&mut input)? {
        let path = match &request.payload {
            SmokePayload::Path(payload) => payload.path.as_str(),
            SmokePayload::Php(payload) => payload.request_uri(),
        };
        if path == "/crash" {
            std::process::exit(42);
        }

        if path == "/hang" {
            std::thread::sleep(std::time::Duration::from_secs(60));
        }

        if path == "/malformed" {
            write_frame(
                &mut output,
                &WorkerResponseFrame::RequestDone {
                    request_id: request.request_id,
                    identity,
                    shutdown: None,
                },
            )?;

            continue;
        }

        let body = match &request.payload {
            SmokePayload::Php(payload) => serde_json::to_vec(payload)?,
            SmokePayload::Path(payload) => match payload.path.as_str() {
                "/asset.txt" => b"static-smoke".to_vec(),
                path if path.starts_with("/env/") => {
                    let key = path.trim_start_matches("/env/");
                    format!(
                        "{key}={}",
                        std::env::var(key).unwrap_or_else(|_| "<missing>".to_string())
                    )
                    .into_bytes()
                }
                path if path.contains("/sleep/") => {
                    let millis = path
                        .rsplit_once('/')
                        .and_then(|(_, millis)| millis.parse::<u64>().ok())
                        .unwrap_or(250);
                    std::thread::sleep(std::time::Duration::from_millis(millis));

                    format!(
                        "pid-{}:generation-{}:{path}",
                        std::process::id(),
                        identity.generation().get()
                    )
                    .into_bytes()
                }
                path => format!("generation-{}:{path}", identity.generation().get()).into_bytes(),
            },
        };

        write_frame(
            &mut output,
            &WorkerResponseFrame::Head {
                request_id: request.request_id,
                identity,
                status: 200,
                headers: vec![("content-type".to_string(), "text/plain".to_string())],
                shutdown: None,
            },
        )?;
        write_frame(
            &mut output,
            &WorkerResponseFrame::Body {
                request_id: request.request_id,
                identity,
                bytes: body,
            },
        )?;
        write_frame(
            &mut output,
            &WorkerResponseFrame::ResponseEnd {
                request_id: request.request_id,
                identity,
                shutdown: None,
            },
        )?;
        write_frame(
            &mut output,
            &WorkerResponseFrame::RequestDone {
                request_id: request.request_id,
                identity,
                shutdown: None,
            },
        )?;
    }

    if mode == "ignore-eof" {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }

    Ok(())
}
