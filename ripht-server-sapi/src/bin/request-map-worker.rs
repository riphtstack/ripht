use std::io::{Read, Write};
use std::num::NonZeroU32;

use ripht_server::{
    PROTOCOL_VERSION, PhpRequestFrame, WorkerIdentity, WorkerInit, WorkerReady, WorkerRequest,
    WorkerResponseFrame, read_frame, write_frame,
};
use ripht_server_sapi::execution_context;
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
struct RequestMapInit {
    application: String,
}

#[derive(Serialize)]
struct MappedRequest {
    script_path: String,
    server_vars: Vec<(String, String)>,
    input: Vec<u8>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().nth(1).as_deref() != Some("--worker") {
        return Err("request-map worker requires --worker".into());
    }
    let mut input = std::io::stdin().lock();
    let mut output = std::io::stdout().lock();
    let init: WorkerInit<RequestMapInit> = read_frame(&mut input)?.ok_or("missing init")?;
    let _application = init.payload.application;
    let pid = NonZeroU32::new(std::process::id()).ok_or("zero PID")?;
    let identity = WorkerIdentity::new(init.slot_id, init.generation, pid);
    write_frame(
        &mut output,
        &WorkerReady {
            protocol: PROTOCOL_VERSION,
            identity,
        },
    )?;

    while let Some(request) = read_frame::<WorkerRequest<PhpRequestFrame>>(&mut input)? {
        let context = execution_context(&request.payload)?;
        let body = serde_json::to_vec(&MappedRequest {
            script_path: context.script_path.to_string_lossy().into_owned(),
            server_vars: context.server_vars.into_vec(),
            input: context.input,
        })?;
        write_frame(
            &mut output,
            &WorkerResponseFrame::Head {
                request_id: request.request_id,
                identity,
                status: 200,
                headers: vec![("content-type".to_string(), "application/json".to_string())],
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

    output.flush()?;
    let mut discard = Vec::new();
    let _ = input.read_to_end(&mut discard);

    Ok(())
}
