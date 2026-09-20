//! The spike's worker process.
//!
//! This is `PhpWorker::serve` from `ripht-php-worker` with four differences,
//! each forced by the same fact: `serve` keeps its response writer private, so
//! a native cannot share it.
//!
//! - the response writer is a [`SharedOutput`] this file owns and gives to both
//!   the production response session and the native;
//! - stdin passes through [`spawn_demux`] on its way to the production
//!   `WorkerInput`, so a `host_reply` frame reaches the native instead of being
//!   refused as an unknown kind;
//! - the request's `ExecutionControl` is published to the native;
//! - application stdout is redirected to `/dev/null` instead of the host's
//!   private descriptor 3, which is not the question here.
//!
//! Everything else is production code: `WorkerInput` (the real reader thread
//! that applies `Control` frames), `WorkerResponseSession`, `execution_context`,
//! the protocol frames, and `RiphtSapi::execute_with_sink_and_options`.

use std::fs::File;
use std::io;
use std::num::NonZeroU32;
use std::os::fd::{AsFd, AsRawFd};
use std::process::ExitCode;
use std::sync::Arc;

use host_request_transport_spike::host_call;
use host_request_transport_spike::mailbox::{Mailbox, spawn_demux};
use host_request_transport_spike::output::SharedOutput;
use ripht_php_protocol::{
    DEFAULT_RESPONSE_BUFFER_LIMIT, PROTOCOL_VERSION, PhpRequestFrame, WorkerIdentity, WorkerInit,
    WorkerReady, WorkerRuntimeIdentity, read_frame, write_frame,
};
use ripht_php_sapi::native;
use ripht_php_sapi::{RiphtSapi, SapiConfig};
use ripht_php_worker::{WorkerInput, WorkerResponseSession, execution_context};

fn main() -> ExitCode {
    match serve() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("spike worker stopped: {error}");

            ExitCode::FAILURE
        }
    }
}

/// Keeps the protocol stream private and points fd 1 at `/dev/null`, so a stray
/// `printf` from PHP or an extension cannot land inside a frame.
fn protocol_stream() -> io::Result<File> {
    let response = io::stdout().as_fd().try_clone_to_owned()?;
    let null = File::options().write(true).open("/dev/null")?;

    // SAFETY: `dup2` reads two live descriptors: `null` owns one for the
    // duration of the call and fd 1 is the process's standard output.
    if unsafe { libc::dup2(null.as_raw_fd(), libc::STDOUT_FILENO) } < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(File::from(response))
}

fn serve() -> Result<(), Box<dyn std::error::Error>> {
    let mut stdin = io::stdin();
    let init: WorkerInit<serde_json::Value> =
        read_frame(&mut stdin)?.ok_or("worker input ended before the init frame")?;

    if init.protocol != PROTOCOL_VERSION {
        return Err(format!("parent speaks protocol {}", init.protocol).into());
    }

    let pid = NonZeroU32::new(std::process::id()).ok_or("process id must be nonzero")?;
    let identity = WorkerIdentity::new(init.slot_id, init.generation, pid);
    let output = SharedOutput::new(protocol_stream()?);

    native::configure(SapiConfig::new().sapi_name("embed"), host_call::functions())?;

    let sapi = RiphtSapi::try_instance()?;
    let mailbox = Arc::new(Mailbox::default());

    host_call::install(output.clone(), Arc::clone(&mailbox))?;

    let (reader_end, demux) = spawn_demux(stdin, Arc::clone(&mailbox))?;
    let input = WorkerInput::<PhpRequestFrame>::spawn(reader_end, identity)?;
    let mut ready_output = output.clone();

    write_frame(
        &mut ready_output,
        &WorkerReady {
            protocol: PROTOCOL_VERSION,
            identity,
            runtime: WorkerRuntimeIdentity::try_new(
                "fixture:host-request-transport-spike",
                "8.5",
                Vec::new(),
            )?,
        },
    )?;

    while let Some(request) = input.next_request()? {
        let request_id = request.request_id();
        let request_identity = request.identity();

        host_call::begin_request(request_id, request_identity, Arc::clone(request.control()));

        let (payload, options) = request.into_payload_and_options();
        let mut session = WorkerResponseSession::with_buffer_limit(
            output.clone(),
            request_id,
            request_identity,
            DEFAULT_RESPONSE_BUFFER_LIMIT,
        );
        let sink = session.take_sink()?;
        let context = execution_context(&payload)?;
        let report = sapi.execute_with_sink_and_options(context, sink, options)?;
        let completed = input.complete(request_id, request_identity)?;

        host_call::end_request();
        session.complete(report, completed)?;
    }

    input.join()?;
    demux.join().map_err(|_| "demux thread panicked")?;

    Ok(())
}
