use std::num::NonZeroU32;

use ripht_server::{
    PROTOCOL_VERSION, SmokeInit, SmokeRequest, WorkerIdentity, WorkerInit, WorkerReady,
    WorkerRequest, WorkerResponseFrame, read_frame, write_frame,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().nth(1).as_deref() != Some("--worker") {
        return Err("smoke binary runs only in --worker mode".into());
    }

    let mut input = std::io::stdin().lock();
    let mut output = std::io::stdout().lock();
    let init: WorkerInit<SmokeInit> = read_frame(&mut input)?.ok_or("missing init")?;
    let pid = NonZeroU32::new(std::process::id()).ok_or("zero pid")?;
    let identity = WorkerIdentity::new(init.slot_id, init.generation, pid);

    write_frame(
        &mut output,
        &WorkerReady {
            protocol: PROTOCOL_VERSION,
            identity,
        },
    )?;

    while let Some(request) = read_frame::<WorkerRequest<SmokeRequest>>(&mut input)? {
        if request.payload.path == "/crash" {
            std::process::exit(42);
        }

        if request.payload.path == "/hang" {
            std::thread::sleep(std::time::Duration::from_secs(60));
        }

        if request.payload.path == "/malformed" {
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

        let body = match request.payload.path.as_str() {
            "/asset.txt" => b"static-smoke".to_vec(),
            path => format!("front-controller:{path}").into_bytes(),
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

    Ok(())
}
