//! A scripted worker for host tests. It responds to the executed worker's
//! handshake on its own stdin and stdout, so pools that run it use
//! `ProcessModel::Exec`.

use std::io::{Read, Write};
use std::num::NonZeroU32;

use ripht_php_protocol::{
    FrameBytes, HostCallResult, HostRequestKind, PROTOCOL_VERSION, PhpRequestFrame,
    TraceSelectionRefusal, WorkerAbortReason, WorkerControlAction, WorkerExecutionReport,
    WorkerIdentity, WorkerInit, WorkerInputFrame, WorkerReady, WorkerResponseFrame,
    WorkerRuntimeIdentity, WorkerTraceNode, read_frame, read_versioned_frame, write_frame,
    write_versioned_frame,
};
use serde::{Deserialize, Serialize};

fn marker_event(marker: Option<&String>, event: &str) -> std::io::Result<()> {
    let Some(marker) = marker else {
        return Ok(());
    };
    let events = format!("{marker}.events");
    let mut output = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(events)?;
    output.write_all(format!("{event}\n").as_bytes())
}

fn wait_for_signal(
    marker: Option<&String>,
    suffix: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let marker = marker.ok_or("fixture marker is required")?;
    let signal = format!("{marker}.{suffix}");
    for _ in 0..30_000 {
        if std::path::Path::new(&signal).exists() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }

    Err(format!("fixture signal timed out: {signal}").into())
}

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

impl FrameBytes for SmokePayload {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Path(_) => &[],
            Self::Php(payload) => payload.bytes(),
        }
    }

    fn bytes_mut(&mut self) -> Option<&mut Vec<u8>> {
        match self {
            Self::Path(_) => None,
            Self::Php(payload) => payload.bytes_mut(),
        }
    }
}

/// The worker side of a native function that calls a host handler: one call,
/// the reply read before anything else, and a response that lists its bytes.
///
/// - `echo` calls `echo` with the bytes `0..=255` and responds with the result.
/// - `split` calls `after-split` and writes the first half of its next frame
///   before reading the reply, so the host's read of that frame is in flight
///   when the handler responds; the rest follows the reply.
/// - `until-closed` streams a first event, calls `hold`, and waits for the
///   host's `client_closed` control instead of a reply, as a native whose
///   client left does; then it finishes the response.
/// - `traces` calls `hold` and then writes three traces, one more than a
///   request may carry, and waits for the host to end it.
fn host_call(
    script: &str,
    request_id: u64,
    identity: WorkerIdentity,
    input: &mut impl Read,
    output: &mut impl Write,
) -> Result<(), Box<dyn std::error::Error>> {
    let call = |name: &str, payload: Vec<u8>| WorkerResponseFrame::HostCall {
        request_id,
        identity,
        call_id: 1,
        name: name.to_string(),
        payload,
        wait_ms: 10_000,
    };
    let head = |content_type: &str| WorkerResponseFrame::Head {
        request_id,
        identity,
        status: 200,
        headers: vec![("content-type".to_string(), content_type.into())],
    };
    let body = |bytes: Vec<u8>| WorkerResponseFrame::Body {
        request_id,
        identity,
        bytes,
    };
    let reply = match script {
        "echo" => {
            write_frame(output, &call("echo", (0..=u8::MAX).collect()))?;
            let reply = host_call_reply(input, request_id, identity)?;

            write_frame(output, &head("application/json"))?;

            reply
        }
        "split" => {
            let mut framed = Vec::new();

            write_frame(&mut framed, &head("application/json"))?;

            let (first, rest) = framed.split_at(framed.len() / 2);

            write_frame(output, &call("after-split", b"split".to_vec()))?;
            output.write_all(first)?;
            output.flush()?;

            let reply = host_call_reply(input, request_id, identity)?;

            output.write_all(rest)?;
            output.flush()?;

            reply
        }
        "until-closed" => {
            write_frame(output, &head("text/event-stream"))?;
            write_frame(output, &body(b"data: open\n\n".to_vec()))?;
            write_frame(
                output,
                &WorkerResponseFrame::Flush {
                    request_id,
                    identity,
                },
            )?;
            write_frame(output, &call("hold", Vec::new()))?;

            match read_frame::<WorkerInputFrame<SmokePayload>>(input)?
                .ok_or("missing client close")?
            {
                WorkerInputFrame::Control {
                    action: WorkerControlAction::ClientClosed,
                    ..
                } => {}
                other => {
                    return Err(format!("expected client_closed, read {}", other.kind()).into());
                }
            }

            b"closed".to_vec()
        }
        "traces" => {
            write_frame(output, &call("hold", Vec::new()))?;

            for _ in 0..3 {
                write_frame(
                    output,
                    &WorkerResponseFrame::Trace {
                        request_id,
                        identity,
                        names: Vec::new(),
                        nodes: Vec::new(),
                        dropped: 0,
                        started_unix_ns: 0,
                        types: Vec::new(),
                    },
                )?;
            }

            std::thread::sleep(std::time::Duration::from_secs(60));

            return Err("the host did not end a request with three traces".into());
        }
        other => return Err(format!("unknown host call script: {other}").into()),
    };

    write_frame(output, &body(serde_json::to_vec(&reply)?))?;
    write_frame(
        output,
        &WorkerResponseFrame::ResponseEnd {
            request_id,
            identity,
        },
    )?;
    write_frame(
        output,
        &WorkerResponseFrame::RequestDone {
            request_id,
            identity,
            report: WorkerExecutionReport::success(200),
        },
    )?;

    Ok(())
}

/// Reads the reply to call 1 of the request, which must be the next frame, and
/// returns the handler's bytes.
fn host_call_reply(
    input: &mut impl Read,
    request_id: u64,
    identity: WorkerIdentity,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    match read_frame::<WorkerInputFrame<SmokePayload>>(input)?.ok_or("missing host call reply")? {
        WorkerInputFrame::HostCallReply {
            request_id: reply_request,
            identity: reply_identity,
            call_id: 1,
            result: HostCallResult::Ok { payload },
        } if reply_request == request_id && reply_identity == identity => Ok(payload),
        other => Err(format!("expected the host call reply, read {}", other.kind()).into()),
    }
}

/// The frame streams a host gives an executed worker: stdin and stdout on Unix,
/// and on Windows the pipe client ends `WORKER_CHANNEL_ENV` names.
#[cfg(unix)]
fn frame_streams() -> std::io::Result<(Box<dyn Read>, Box<dyn Write>)> {
    Ok((
        Box::new(std::io::stdin().lock()),
        Box::new(std::io::stdout().lock()),
    ))
}

#[cfg(windows)]
fn frame_streams() -> std::io::Result<(Box<dyn Read>, Box<dyn Write>)> {
    use std::os::windows::io::FromRawHandle;

    let value = std::env::var(ripht_php_protocol::WORKER_CHANNEL_ENV)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    let mut handles = value.split(',').map(|part| {
        part.parse::<usize>()
            .map_err(|error| std::io::Error::other(error.to_string()))
    });
    let mut take = || -> std::io::Result<std::fs::File> {
        let raw = handles
            .next()
            .ok_or_else(|| std::io::Error::other("missing a frame pipe handle"))??;
        // SAFETY: the host lists each client end for this worker alone.
        Ok(unsafe { std::fs::File::from_raw_handle(raw as std::os::windows::io::RawHandle) })
    };
    let input = take()?;
    let output = take()?;

    Ok((Box::new(input), Box::new(output)))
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

    if mode == "refusable"
        && marker
            .as_ref()
            .is_some_and(|marker| std::path::Path::new(&format!("{marker}.refuse")).exists())
    {
        std::process::exit(3);
    }

    if mode == "truncated-ready" {
        let (_, mut output) = frame_streams()?;
        output.write_all(&16_u32.to_be_bytes())?;
        output.write_all(b"{")?;
        output.flush()?;

        return Ok(());
    }

    let (mut input, mut output) = frame_streams()?;
    let init: WorkerInit<SmokeInit> = read_versioned_frame(&mut input)?.ok_or("missing init")?;
    let _application = init.payload.application;
    let pid = NonZeroU32::new(std::process::id()).ok_or("zero pid")?;
    let ready_pid = if mode == "wrong-identity" {
        NonZeroU32::new(pid.get().saturating_add(1)).ok_or("zero wrong pid")?
    } else {
        pid
    };
    let identity = WorkerIdentity::new(init.slot_id, init.generation, pid);
    let runtime = WorkerRuntimeIdentity::try_new(
        std::env::var("RIPHT_SMOKE_RUNTIME_FINGERPRINT")
            .unwrap_or_else(|_| String::from("fixture:smoke")),
        std::env::var("RIPHT_SMOKE_RUNTIME_PHP_VERSION").unwrap_or_else(|_| String::from("smoke")),
        Vec::new(),
    )?;

    if mode == "blocked-replacement-ready" && spawn_count > 1 {
        marker_event(marker.as_ref(), "replacement_waiting")?;
        wait_for_signal(marker.as_ref(), "ready")?;
    }

    write_versioned_frame(
        &mut output,
        &WorkerReady {
            protocol: PROTOCOL_VERSION,
            identity: WorkerIdentity::new(init.slot_id, init.generation, ready_pid),
            runtime,
            extension_fingerprint: std::env::var("RIPHT_SMOKE_EXTENSIONS").unwrap_or_default(),
        },
    )?;

    if mode == "children-ready" {
        write_frame(
            &mut output,
            &WorkerResponseFrame::ChildrenReady { identity, count: 3 },
        )?;
    }

    if mode == "no-read-request"
        || (matches!(mode.as_str(), "no-read-once" | "no-read-once-hold") && spawn_count == 1)
    {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }

    if mode == "exit-once" && spawn_count == 1 {
        std::process::exit(42);
    }

    if mode == "exit-replacement" && spawn_count > 1 {
        std::process::exit(3);
    }

    if mode == "finish-once" && spawn_count == 1 {
        return Ok(());
    }

    let mut trace_revision = None;
    let mut trace_patterns = None;
    let mut trace_refusal = None;
    let mut request_count = 0_u64;

    while let Some(frame) = read_frame::<WorkerInputFrame<SmokePayload>>(&mut input)? {
        let (request_id, payload) = match frame {
            WorkerInputFrame::ConfigureTrace {
                revision,
                include,
                exclude,
                ..
            } => {
                if trace_revision.is_none_or(|seen| revision > seen) {
                    trace_revision = Some(revision);

                    if matches!(
                        mode.as_str(),
                        "unarmed-trace" | "repeat-trace-refusal" | "late-trace-refusal"
                    ) {
                        trace_refusal = Some(revision);
                    } else {
                        trace_patterns = Some((include, exclude));
                    }
                }
                continue;
            }
            WorkerInputFrame::Request {
                request_id,
                payload,
                ..
            } => (request_id, payload),
            WorkerInputFrame::Control { .. }
            | WorkerInputFrame::HostReply { .. }
            | WorkerInputFrame::HostCallReply { .. } => continue,
        };

        request_count += 1;
        let refusal_revision = match mode.as_str() {
            "repeat-trace-refusal" => trace_refusal,
            "late-trace-refusal" if request_count == 1 => None,
            _ => trace_refusal.take(),
        };
        if let Some(revision) = refusal_revision {
            write_frame(
                &mut output,
                &WorkerResponseFrame::TraceSelectionRefused {
                    request_id,
                    identity,
                    revision,
                    refusal: TraceSelectionRefusal::ObserverNotRegistered,
                },
            )?;
        }

        let path = match &payload {
            SmokePayload::Path(payload) => payload.path.as_str(),
            SmokePayload::Php(payload) => payload.request_uri(),
        };
        if path == "/crash" {
            std::process::exit(42);
        }

        // The status PHP's hard memory limit ends a worker with.
        if path == "/hard-memory-limit" {
            std::process::exit(137);
        }

        if path == "/hang" {
            std::thread::sleep(std::time::Duration::from_secs(60));
        }

        if matches!(
            mode.as_str(),
            "hold-request" | "no-read-once-hold" | "hold-response-no-read"
        ) && path == "/hold"
        {
            marker_event(marker.as_ref(), "hold_entered")?;
            wait_for_signal(marker.as_ref(), "release")?;
        }
        if matches!(
            mode.as_str(),
            "hold-request" | "no-read-once-hold" | "hold-response-no-read"
        ) && path == "/trace-hold"
        {
            marker_event(marker.as_ref(), "trace_entered")?;
            wait_for_signal(marker.as_ref(), "trace_release")?;
        }

        let received_control = if path == "/await-control" {
            let control = read_frame::<WorkerInputFrame<SmokePayload>>(&mut input)?
                .ok_or("missing worker control")?;
            let WorkerInputFrame::Control {
                request_id: control_request,
                identity: control_identity,
                action,
            } = control
            else {
                return Err("worker received a request while awaiting control".into());
            };

            if control_request != request_id || control_identity != identity {
                return Err("worker control identity mismatch".into());
            }

            Some(match action {
                WorkerControlAction::ClientClosed => "client_closed",
                WorkerControlAction::HostAbort => "host_abort",
                WorkerControlAction::DeadlineExceeded => "deadline_exceeded",
            })
        } else {
            None
        };

        // The worker side of a native function that asks the host something: one
        // request per step, each receiving a reply the worker waits for. The
        // decisions come back as the response body, in the order they were asked.
        if mode == "host-call"
            && let Some(script) = path.strip_prefix("/host-call/")
        {
            host_call(script, request_id, identity, &mut input, &mut output)?;

            continue;
        }

        if mode == "host-request"
            && let Some(script) = path.strip_prefix("/host-request/")
        {
            // Asks for the host's status as fast as it can write and never reads
            // a reply, so the request ends only when the host ends it.
            if script == "flood" {
                let mut call_id: u64 = 0;

                loop {
                    call_id += 1;

                    write_frame(
                        &mut output,
                        &WorkerResponseFrame::HostRequest {
                            request_id,
                            identity,
                            call_id,
                            request: HostRequestKind::Status,
                        },
                    )?;
                }
            }

            let requests: &[HostRequestKind] = match script {
                "status" => &[HostRequestKind::Status],
                "drain" => &[HostRequestKind::Drain],
                "drain-twice" => &[HostRequestKind::Drain, HostRequestKind::Drain],
                "recycle" => &[HostRequestKind::RecycleWorker],
                other => return Err(format!("unknown host request script: {other}").into()),
            };
            let mut decisions = Vec::new();

            for (index, request) in requests.iter().enumerate() {
                let call_id = index as u64 + 1;

                write_frame(
                    &mut output,
                    &WorkerResponseFrame::HostRequest {
                        request_id,
                        identity,
                        call_id,
                        request: *request,
                    },
                )?;

                let reply = read_frame::<WorkerInputFrame<SmokePayload>>(&mut input)?
                    .ok_or("missing host reply")?;
                let WorkerInputFrame::HostReply {
                    request_id: reply_request,
                    identity: reply_identity,
                    call_id: reply_call,
                    decision,
                } = reply
                else {
                    return Err("worker received a request while awaiting a host reply".into());
                };

                if reply_request != request_id
                    || reply_identity != identity
                    || reply_call != call_id
                {
                    return Err("host reply identity mismatch".into());
                }

                decisions.push(decision);
            }

            write_frame(
                &mut output,
                &WorkerResponseFrame::Head {
                    request_id,
                    identity,
                    status: 200,
                    headers: vec![("content-type".to_string(), b"application/json".to_vec())],
                },
            )?;
            write_frame(
                &mut output,
                &WorkerResponseFrame::Body {
                    request_id,
                    identity,
                    bytes: serde_json::to_vec(&decisions)?,
                },
            )?;
            write_frame(
                &mut output,
                &WorkerResponseFrame::ResponseEnd {
                    request_id,
                    identity,
                },
            )?;
            write_frame(
                &mut output,
                &WorkerResponseFrame::RequestDone {
                    request_id,
                    identity,
                    report: WorkerExecutionReport::success(200),
                },
            )?;

            continue;
        }

        if path == "/malformed" {
            write_frame(
                &mut output,
                &WorkerResponseFrame::RequestDone {
                    request_id,
                    identity,
                    report: WorkerExecutionReport::success(500),
                },
            )?;

            continue;
        }

        let aborts = match path {
            "/response-abort" => Some(WorkerAbortReason::SinkFailure),
            "/deadline-abort" | "/deadline-abort-after-head" => {
                Some(WorkerAbortReason::DeadlineExceeded)
            }
            "/host-abort" => Some(WorkerAbortReason::HostAbort),
            _ => None,
        };

        if let Some(reason) = aborts {
            let mut report = WorkerExecutionReport::success(500);
            report.aborted = true;
            report.abort_reason = Some(reason);

            if path == "/deadline-abort-after-head" {
                write_frame(
                    &mut output,
                    &WorkerResponseFrame::Head {
                        request_id,
                        identity,
                        status: 200,
                        headers: vec![("content-type".to_string(), b"text/plain".to_vec())],
                    },
                )?;
            }
            write_frame(
                &mut output,
                &WorkerResponseFrame::ResponseAbort {
                    request_id,
                    identity,
                    reason,
                },
            )?;
            write_frame(
                &mut output,
                &WorkerResponseFrame::RequestDone {
                    request_id,
                    identity,
                    report,
                },
            )?;
            continue;
        }

        // A traced request: the tree ships on its own frame between the terminal
        // response frame and the completion report. Both terminal frames are
        // covered, because the worker emits a trace whenever the response is
        // finished *or* aborted.
        let trace_selected = trace_patterns.as_ref().is_some_and(|(include, exclude)| {
            include
                .iter()
                .any(|pattern| pattern == "App\\Http\\Kernel::handle" || pattern == "App\\*")
                && !exclude
                    .iter()
                    .any(|pattern| pattern == "App\\Http\\Kernel::handle" || pattern == "App\\*")
        });

        if matches!(path, "/trace" | "/trace-abort" | "/trace-hold") && trace_selected {
            marker_event(
                marker.as_ref(),
                &format!(
                    "trace_identity:{}:{}:{}",
                    identity.slot_id(),
                    identity.generation(),
                    identity.pid()
                ),
            )?;
            let aborted = path == "/trace-abort";
            let mut report = WorkerExecutionReport::success(if aborted { 500 } else { 200 });

            if aborted {
                // ClientClosed, not SinkFailure: on a real sink failure the
                // worker bails before emitting either the trace or the
                // completion report, so that pairing never reaches a host.
                report.aborted = true;
                report.abort_reason = Some(WorkerAbortReason::ClientClosed);
                write_frame(
                    &mut output,
                    &WorkerResponseFrame::ResponseAbort {
                        request_id,
                        identity,
                        reason: WorkerAbortReason::ClientClosed,
                    },
                )?;
            } else {
                write_frame(
                    &mut output,
                    &WorkerResponseFrame::Head {
                        request_id,
                        identity,
                        status: 200,
                        headers: vec![("content-type".to_string(), b"text/plain".to_vec())],
                    },
                )?;
                write_frame(
                    &mut output,
                    &WorkerResponseFrame::Body {
                        request_id,
                        identity,
                        bytes: b"traced".to_vec(),
                    },
                )?;
                write_frame(
                    &mut output,
                    &WorkerResponseFrame::ResponseEnd {
                        request_id,
                        identity,
                    },
                )?;
            }

            write_frame(
                &mut output,
                &WorkerResponseFrame::Trace {
                    request_id,
                    identity,
                    names: vec!["App\\Http\\Kernel::handle".to_string()],
                    nodes: vec![WorkerTraceNode {
                        parent: None,
                        name: 0,
                        elapsed_ns: 4_200,
                        depth: 0,
                        started_ns: 0,
                    }],
                    dropped: 0,
                    started_unix_ns: 0,
                    types: Vec::new(),
                },
            )?;
            write_frame(
                &mut output,
                &WorkerResponseFrame::RequestDone {
                    request_id,
                    identity,
                    report,
                },
            )?;

            continue;
        }

        if matches!(
            path,
            "/sse-head-flush" | "/sse-204-flush" | "/sse-205-flush" | "/sse-304-flush"
        ) {
            let status = match path {
                "/sse-204-flush" => 204,
                "/sse-205-flush" => 205,
                "/sse-304-flush" => 304,
                _ => 200,
            };
            let mut headers = vec![("content-type".to_string(), b"text/event-stream".to_vec())];
            if status == 205 {
                headers.push(("content-length".to_string(), b"0".to_vec()));
            } else if status == 304 {
                headers.push(("content-length".to_string(), b"42".to_vec()));
            }
            write_frame(
                &mut output,
                &WorkerResponseFrame::Head {
                    request_id,
                    identity,
                    status,
                    headers,
                },
            )?;
            if path == "/sse-head-flush" {
                write_frame(
                    &mut output,
                    &WorkerResponseFrame::Body {
                        request_id,
                        identity,
                        bytes: b"data: head\n\n".to_vec(),
                    },
                )?;
            }
            write_frame(
                &mut output,
                &WorkerResponseFrame::Flush {
                    request_id,
                    identity,
                },
            )?;
            write_frame(
                &mut output,
                &WorkerResponseFrame::ResponseEnd {
                    request_id,
                    identity,
                },
            )?;
            write_frame(
                &mut output,
                &WorkerResponseFrame::RequestDone {
                    request_id,
                    identity,
                    report: WorkerExecutionReport::success(status),
                },
            )?;
            continue;
        }

        // `/held/<channel>` grants a hold and ends; `/held-wait/<channel>`
        // waits for the `release` signal after its first event.
        if let Some((wait, channel)) = path
            .strip_prefix("/held/")
            .map(|channel| (false, channel))
            .or_else(|| {
                path.strip_prefix("/held-wait/")
                    .map(|channel| (true, channel))
            })
        {
            write_frame(
                &mut output,
                &WorkerResponseFrame::Head {
                    request_id,
                    identity,
                    status: 200,
                    headers: vec![
                        ("content-type".to_string(), b"text/event-stream".to_vec()),
                        ("ripht-stream".to_string(), channel.into()),
                    ],
                },
            )?;
            write_frame(
                &mut output,
                &WorkerResponseFrame::Body {
                    request_id,
                    identity,
                    bytes: b"retry: 3000\n\n".to_vec(),
                },
            )?;
            write_frame(
                &mut output,
                &WorkerResponseFrame::Flush {
                    request_id,
                    identity,
                },
            )?;
            if wait {
                marker_event(marker.as_ref(), "held_head")?;
                wait_for_signal(marker.as_ref(), "release")?;
            }
            write_frame(
                &mut output,
                &WorkerResponseFrame::ResponseEnd {
                    request_id,
                    identity,
                },
            )?;
            write_frame(
                &mut output,
                &WorkerResponseFrame::RequestDone {
                    request_id,
                    identity,
                    report: WorkerExecutionReport::success(200),
                },
            )?;
            continue;
        }

        if path == "/ordinary-flush" {
            write_frame(
                &mut output,
                &WorkerResponseFrame::Head {
                    request_id,
                    identity,
                    status: 200,
                    headers: vec![("content-type".to_string(), b"text/plain".to_vec())],
                },
            )?;
            write_frame(
                &mut output,
                &WorkerResponseFrame::Flush {
                    request_id,
                    identity,
                },
            )?;
            write_frame(
                &mut output,
                &WorkerResponseFrame::ResponseEnd {
                    request_id,
                    identity,
                },
            )?;
            write_frame(
                &mut output,
                &WorkerResponseFrame::RequestDone {
                    request_id,
                    identity,
                    report: WorkerExecutionReport::success(200),
                },
            )?;
            continue;
        }

        // `/held-disconnect/<channel>` grants a hold, and streams like
        // `/sse-disconnect` until its client leaves.
        let disconnect_channel = path.strip_prefix("/held-disconnect/");
        let until_disconnect = path == "/sse-disconnect" || disconnect_channel.is_some();

        if until_disconnect || matches!(path, "/sse-barrier" | "/sse-backpressure") {
            let mut headers = vec![("content-type".to_string(), b"text/event-stream".to_vec())];

            if let Some(channel) = disconnect_channel {
                headers.push(("ripht-stream".to_string(), channel.into()));
            }
            write_frame(
                &mut output,
                &WorkerResponseFrame::Head {
                    request_id,
                    identity,
                    status: 200,
                    headers,
                },
            )?;
            write_frame(
                &mut output,
                &WorkerResponseFrame::Body {
                    request_id,
                    identity,
                    bytes: b"data: first\n\n".to_vec(),
                },
            )?;
            write_frame(
                &mut output,
                &WorkerResponseFrame::Flush {
                    request_id,
                    identity,
                },
            )?;
            marker_event(marker.as_ref(), "sse_first")?;

            if until_disconnect {
                let control = read_frame::<WorkerInputFrame<SmokePayload>>(&mut input)?
                    .ok_or("missing client-close control")?;
                let WorkerInputFrame::Control {
                    request_id: control_request,
                    identity: control_identity,
                    action: WorkerControlAction::ClientClosed,
                } = control
                else {
                    return Err("disconnect fixture received unexpected input".into());
                };
                if control_request != request_id || control_identity != identity {
                    return Err("disconnect control identity mismatch".into());
                }
                marker_event(marker.as_ref(), "client_closed")?;
            } else if path == "/sse-backpressure" {
                let chunk = vec![b'x'; 512 * 1024];
                for index in 0..32 {
                    write_frame(
                        &mut output,
                        &WorkerResponseFrame::Body {
                            request_id,
                            identity,
                            bytes: chunk.clone(),
                        },
                    )?;
                    marker_event(marker.as_ref(), &format!("body_{index}"))?;
                }
            } else {
                wait_for_signal(marker.as_ref(), "continue")?;
                write_frame(
                    &mut output,
                    &WorkerResponseFrame::Body {
                        request_id,
                        identity,
                        bytes: b"data: second\n\n".to_vec(),
                    },
                )?;
            }

            write_frame(
                &mut output,
                &WorkerResponseFrame::ResponseEnd {
                    request_id,
                    identity,
                },
            )?;
            let mut report = WorkerExecutionReport::success(200);
            if until_disconnect {
                report.aborted = true;
                report.client_closed = true;
                report.abort_reason = Some(WorkerAbortReason::ClientClosed);
                marker_event(marker.as_ref(), "report_client_closed")?;
            }
            write_frame(
                &mut output,
                &WorkerResponseFrame::RequestDone {
                    request_id,
                    identity,
                    report,
                },
            )?;
            continue;
        }

        if path == "/posthead-malformed" {
            for _ in 0..2 {
                write_frame(
                    &mut output,
                    &WorkerResponseFrame::Head {
                        request_id,
                        identity,
                        status: 200,
                        headers: vec![("content-type".to_string(), b"text/event-stream".to_vec())],
                    },
                )?;
            }
            continue;
        }

        if path == "/posthead-host-abort" {
            write_frame(
                &mut output,
                &WorkerResponseFrame::Head {
                    request_id,
                    identity,
                    status: 200,
                    headers: vec![("content-type".to_string(), b"text/event-stream".to_vec())],
                },
            )?;
            write_frame(
                &mut output,
                &WorkerResponseFrame::Body {
                    request_id,
                    identity,
                    bytes: b"adapter-fail".to_vec(),
                },
            )?;
            let control = read_frame::<WorkerInputFrame<SmokePayload>>(&mut input)?
                .ok_or("missing host-abort control")?;
            let WorkerInputFrame::Control {
                request_id: control_request,
                identity: control_identity,
                action: WorkerControlAction::HostAbort,
            } = control
            else {
                return Err("post-head fixture received unexpected input".into());
            };
            if control_request != request_id || control_identity != identity {
                return Err("post-head host-abort identity mismatch".into());
            }
            marker_event(marker.as_ref(), "host_abort")?;
            write_frame(
                &mut output,
                &WorkerResponseFrame::ResponseAbort {
                    request_id,
                    identity,
                    reason: WorkerAbortReason::HostAbort,
                },
            )?;
            let mut report = WorkerExecutionReport::success(500);
            report.aborted = true;
            report.abort_reason = Some(WorkerAbortReason::HostAbort);
            write_frame(
                &mut output,
                &WorkerResponseFrame::RequestDone {
                    request_id,
                    identity,
                    report,
                },
            )?;
            continue;
        }

        if path == "/ordinary-disconnect" {
            let chunk = vec![b'o'; 512 * 1024];
            write_frame(
                &mut output,
                &WorkerResponseFrame::Head {
                    request_id,
                    identity,
                    status: 200,
                    headers: vec![(
                        "content-type".to_string(),
                        b"application/octet-stream".to_vec(),
                    )],
                },
            )?;
            for _ in 0..4 {
                write_frame(
                    &mut output,
                    &WorkerResponseFrame::Body {
                        request_id,
                        identity,
                        bytes: chunk.clone(),
                    },
                )?;
            }
            write_frame(
                &mut output,
                &WorkerResponseFrame::ResponseEnd {
                    request_id,
                    identity,
                },
            )?;
            marker_event(marker.as_ref(), "ordinary_response_end")?;
            wait_for_signal(marker.as_ref(), "ordinary_done")?;
            write_frame(
                &mut output,
                &WorkerResponseFrame::RequestDone {
                    request_id,
                    identity,
                    report: WorkerExecutionReport::success(200),
                },
            )?;
            continue;
        }

        let body = match &payload {
            SmokePayload::Php(payload) => [&serde_json::to_vec(payload)?, payload.body()].concat(),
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
                path => received_control.map_or_else(
                    || format!("generation-{}:{path}", identity.generation().get()).into_bytes(),
                    |action| action.as_bytes().to_vec(),
                ),
            },
        };

        let (status, headers) = match path {
            "/ordinary" => (
                201,
                vec![
                    ("content-type".to_string(), b"text/plain".to_vec()),
                    ("content-length".to_string(), b"8".to_vec()),
                    ("set-cookie".to_string(), b"one=1".to_vec()),
                    ("set-cookie".to_string(), b"two=2".to_vec()),
                ],
            ),
            "/connection-headers" => (
                200,
                [
                    ("Connection", "close"),
                    ("Keep-Alive", "timeout=5"),
                    ("Proxy-Connection", "close"),
                    ("TE", "trailers"),
                    ("Trailer", "X-Sum"),
                    ("Upgrade", "h2c"),
                    ("X-Name", "caf\u{e9}"),
                ]
                .map(|(name, value)| (name.to_string(), value.as_bytes().to_vec()))
                .to_vec(),
            ),
            "/many-headers" => (
                200,
                (0..40_000)
                    .map(|number| (format!("x-{number}"), b"1".to_vec()))
                    .collect(),
            ),
            "/content-length-mismatch" => {
                (200, vec![("content-length".to_string(), b"1".to_vec())])
            }
            "/transfer-encoding" => (
                200,
                vec![("transfer-encoding".to_string(), b"chunked".to_vec())],
            ),
            "/status-204" => (204, vec![("content-length".to_string(), b"0".to_vec())]),
            "/status-205" => (205, vec![("content-length".to_string(), b"9".to_vec())]),
            "/status-304" => (304, vec![("content-length".to_string(), b"42".to_vec())]),
            "/sse-end-barrier" => (
                200,
                vec![("content-type".to_string(), b"text/event-stream".to_vec())],
            ),
            "/status-404" => (404, Vec::new()),
            "/status-500" => (500, Vec::new()),
            "/status-mismatch" => (200, Vec::new()),
            _ => (
                200,
                vec![("content-type".to_string(), b"text/plain".to_vec())],
            ),
        };
        let body = match path {
            "/ordinary" | "/ordinary-barrier" => b"ordinary".to_vec(),
            "/buffer-overflow" => b"0123456789abcdef".to_vec(),
            _ => body,
        };
        write_frame(
            &mut output,
            &WorkerResponseFrame::Head {
                request_id,
                identity,
                status,
                headers,
            },
        )?;
        write_frame(
            &mut output,
            &WorkerResponseFrame::Body {
                request_id,
                identity,
                bytes: body,
            },
        )?;
        if path == "/ordinary-barrier" {
            marker_event(marker.as_ref(), "ordinary_body")?;
            wait_for_signal(marker.as_ref(), "ordinary_end")?;
        }
        write_frame(
            &mut output,
            &WorkerResponseFrame::ResponseEnd {
                request_id,
                identity,
            },
        )?;
        if matches!(path, "/response-end-barrier" | "/sse-end-barrier") {
            marker_event(marker.as_ref(), "response_end")?;
            wait_for_signal(marker.as_ref(), "done")?;
        }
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
        if mode == "hold-response-no-read" && path == "/hold" {
            marker_event(marker.as_ref(), "response_sent")?;
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
    }

    if mode == "ignore-eof" {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }

    Ok(())
}
