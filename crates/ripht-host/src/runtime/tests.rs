use std::num::NonZeroUsize;

use serde::Deserialize;

use super::*;
use crate::host::{Drain, MaintenanceWake};
use crate::{HostFact, RequestId, RequestOutcome, fact_channel};

/// Only a hang takes this long, and less than the `sleep 30` a test starts.
const LIMIT: Duration = Duration::from_secs(20);

async fn read_required<R: AsyncRead + Unpin, T: DeserializeOwned + FrameBytes>(
    reader: &mut R,
) -> Result<T, RuntimeError> {
    PartialFrame::default().read(reader).await?.decode()
}

/// A payload that is only bytes.
#[derive(Deserialize, Serialize)]
struct Upload {
    #[serde(skip)]
    content: Vec<u8>,
}

impl FrameBytes for Upload {
    fn bytes(&self) -> &[u8] {
        &self.content
    }

    fn bytes_mut(&mut self) -> Option<&mut Vec<u8>> {
        Some(&mut self.content)
    }
}

fn upload(content: Vec<u8>) -> Upload {
    Upload { content }
}

#[test]
fn worker_environment_bulk_operations_are_explicit_and_value_free() {
    let secret = "worker-debug-secret";
    let command = WorkerCommand::new(PathBuf::from("/bin/true"))
        .expect("command")
        .overlay_envs([("FIRST", "one"), ("SECRET", secret)])
        .replace_envs([("ONLY", "replacement")])
        .overlay_envs([("ADDED", "overlay")]);

    assert_eq!(command.environment().len(), 2);
    assert_eq!(
        command.environment().get(std::ffi::OsStr::new("ONLY")),
        Some(&OsString::from("replacement"))
    );
    assert_eq!(
        command.environment().get(std::ffi::OsStr::new("ADDED")),
        Some(&OsString::from("overlay"))
    );
    assert!(!format!("{command:?}").contains(secret));
    assert!(!format!("{command:?}").contains("replacement"));
}

#[test]
fn function_tracing_uses_the_exact_private_bootstrap_token() {
    let command = WorkerCommand::new(PathBuf::from("/bin/true"))
        .expect("command")
        .function_tracing(true);
    assert_eq!(
        command
            .environment()
            .get(std::ffi::OsStr::new(ripht_php_protocol::WORKER_TRACE_ENV)),
        Some(&OsString::from(ripht_php_protocol::WORKER_TRACE_TOKEN))
    );

    let command = command.function_tracing(false);
    assert!(
        !command
            .environment()
            .contains_key(std::ffi::OsStr::new(ripht_php_protocol::WORKER_TRACE_ENV))
    );
}

fn descriptor_flags(descriptor: RawFd) -> std::ffi::c_int {
    // SAFETY: F_GETFD reads flags from `descriptor` without a variadic
    // argument. Callers pass a live owned descriptor.
    unsafe { libc::fcntl(descriptor, libc::F_GETFD) }
}

fn wait_for_readable(descriptor: RawFd) {
    let deadline = std::time::Instant::now() + LIMIT;

    loop {
        let now = std::time::Instant::now();
        assert!(now < deadline, "application stdout did not close");
        let timeout = i32::try_from((deadline - now).as_millis())
            .unwrap_or(i32::MAX)
            .max(1);
        let mut watched = libc::pollfd {
            fd: descriptor,
            events: libc::POLLIN,
            revents: 0,
        };

        // SAFETY: `watched` remains initialized and live for this one-entry
        // poll, and `descriptor` is borrowed from the live application socket.
        let ready = unsafe { libc::poll(&mut watched, 1, timeout) };
        if ready > 0 {
            return;
        }
        if ready == 0 {
            panic!("application stdout did not close");
        }

        let error = std::io::Error::last_os_error();
        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted, "{error}");
    }
}

#[test]
fn worker_application_stdout_duplicate_is_close_on_exec() {
    let output = tempfile::tempfile().expect("application stdout file");
    let prepared = WorkerApplicationStdout::duplicate(output.as_fd()).expect("stdout duplicate");
    let descriptor = prepared.descriptor.as_raw_fd();

    assert_ne!(descriptor, WORKER_APPLICATION_STDOUT_FD);
    assert_ne!(descriptor_flags(descriptor) & libc::FD_CLOEXEC, 0);
}

#[tokio::test]
async fn worker_application_stdout_survives_exec_without_replacing_protocol_stdout() {
    let (mut application, application_writer) =
        std::os::unix::net::UnixStream::pair().expect("application stdout pair");
    let prepared =
        WorkerApplicationStdout::duplicate(application_writer.as_fd()).expect("stdout duplicate");
    drop(application_writer);

    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(format!(
            "printf application >&{WORKER_APPLICATION_STDOUT_FD}; printf frame"
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());

    let mut child = prepared.spawn(&mut command).expect("worker process");
    let mut protocol = Vec::new();
    child
        .stdout
        .take()
        .expect("protocol stdout")
        .read_to_end(&mut protocol)
        .await
        .expect("protocol bytes");
    assert!(child.wait().await.expect("worker exit").success());

    let mut application_bytes = Vec::new();
    std::io::Read::read_to_end(&mut application, &mut application_bytes)
        .expect("application bytes");

    assert_eq!(protocol, b"frame");
    assert_eq!(application_bytes, b"application");
}

#[tokio::test]
async fn a_worker_inherits_only_its_stdio_and_application_stdout() {
    let (peer, stray) = crate::process::inheritance::test_support::stray_descriptor();
    let output = tempfile::tempfile().expect("application stdout file");
    let prepared = WorkerApplicationStdout::duplicate(output.as_fd()).expect("stdout duplicate");
    let mut command = Command::new("/bin/sleep");
    command
        .arg("5")
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let _child = prepared.spawn(&mut command).expect("worker process");
    drop(stray);

    crate::process::inheritance::test_support::assert_stray_released(peer);
}

#[test]
fn worker_application_stdout_failed_spawn_releases_parent_owner() {
    let (mut application, application_writer) =
        std::os::unix::net::UnixStream::pair().expect("application stdout pair");
    let prepared =
        WorkerApplicationStdout::duplicate(application_writer.as_fd()).expect("stdout duplicate");
    drop(application_writer);

    let mut command = Command::new("/ripht/missing-worker");

    let error = prepared.spawn(&mut command).expect_err("spawn must fail");
    wait_for_readable(application.as_raw_fd());
    let mut byte = [0_u8; 1];
    let application_read = std::io::Read::read(&mut application, &mut byte);

    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    assert_eq!(application_read.expect("application stdout closes"), 0);
}

#[test]
fn worker_application_stdout_preparation_has_a_named_runtime_error() {
    let error = RuntimeError::WorkerApplicationStdout(std::io::Error::other("duplicate"));

    assert_eq!(
        error.to_string(),
        "worker application stdout preparation failed: duplicate"
    );
}

#[test]
fn runtime_mismatch_names_the_field_that_diverged() {
    let identity = |fingerprint: &str, version: &str, extensions: &[&str]| {
        WorkerRuntimeIdentity::try_new(
            fingerprint,
            version,
            extensions.iter().map(|name| (*name).to_string()).collect(),
        )
        .expect("identity")
    };
    let base = identity("a".repeat(64).as_str(), "8.5.9", &["curl", "igbinary"]);

    let fingerprint_differs = describe_runtime_mismatch(
        &base,
        &identity("b".repeat(64).as_str(), "8.5.9", &["curl", "igbinary"]),
    );
    assert!(fingerprint_differs.contains("expected fingerprint"));

    // Identical fingerprints: only the version or the extension set differs.
    let version_differs = describe_runtime_mismatch(
        &base,
        &identity("a".repeat(64).as_str(), "8.5.7", &["curl", "igbinary"]),
    );
    assert!(version_differs.contains("PHP version differs"));
    assert!(version_differs.contains("8.5.7"));

    let extensions_differ = describe_runtime_mismatch(
        &base,
        &identity("a".repeat(64).as_str(), "8.5.9", &["curl"]),
    );
    assert!(extensions_differ.contains("extensions differ"));
    assert!(extensions_differ.contains("igbinary"));
}

#[test]
fn trace_refusal_requires_the_current_selection_revision() {
    let identity = WorkerIdentity::new(
        2,
        NonZeroU64::new(3).expect("generation"),
        NonZeroU32::new(4).expect("pid"),
    );

    assert!(
        validate_trace_refusal(
            5,
            identity,
            Some(7),
            7,
            &TraceSelectionRefusal::ObserverNotRegistered,
        )
        .is_ok()
    );
    assert!(matches!(
        validate_trace_refusal(
            5,
            identity,
            Some(8),
            7,
            &TraceSelectionRefusal::ObserverNotRegistered,
        ),
        Err(RuntimeError::Protocol(
            ProtocolError::TraceSelectionRevision {
                expected: 8,
                actual: 7,
            }
        ))
    ));
}

fn input_identity() -> WorkerIdentity {
    WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::MIN)
}

fn input_process(
    delayed_read: bool,
) -> (
    Child,
    tokio::process::ChildStdout,
    WorkerInputWriter,
    tokio::task::JoinHandle<()>,
) {
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(if delayed_read {
            "sleep 0.1; cat"
        } else {
            "cat"
        })
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().expect("input process");
    let stdin = child.stdin.take().expect("input stdin");
    let stdout = child.stdout.take().expect("input stdout");
    let (input, owner) = WorkerInputWriter::spawn(stdin);

    (child, stdout, input, owner)
}

#[tokio::test]
async fn queued_control_after_deactivation_emits_no_frame() {
    let (mut child, mut stdout, input, owner) = input_process(false);
    let identity = input_identity();
    let request = WorkerInputFrame::request(7, identity, None, upload(vec![1_u8]));
    input
        .start_request(7, identity, request)
        .await
        .expect("start request");
    let _: WorkerInputFrame<Upload> = read_required(&mut stdout).await.expect("request frame");
    let control = WorkerRequestControl {
        request_id: 7,
        identity,
        input: input.clone(),
    };
    let (entered, release) = input.pause().await.expect("pause input owner");
    entered.await.expect("input owner paused");
    let (result, response) = oneshot::channel();
    input
        .send(WorkerInputCommand::Deactivate {
            request_id: 7,
            identity,
            result,
        })
        .await
        .expect("queue deactivation");
    let queued_control =
        tokio::spawn(async move { control.send(WorkerControlAction::HostAbort).await });
    tokio::task::yield_now().await;
    release.send(()).expect("release input owner");

    response
        .await
        .expect("deactivation result")
        .expect("deactivate request");
    assert!(matches!(
        queued_control.await.expect("control task"),
        Err(RuntimeError::RequestControlInactive)
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), stdout.read_u8())
            .await
            .is_err(),
        "inactive control emitted bytes"
    );

    let next = WorkerInputFrame::request(8, identity, None, upload(vec![2_u8]));
    input
        .start_request(8, identity, next)
        .await
        .expect("start next request");
    let decoded: WorkerInputFrame<Upload> = read_required(&mut stdout)
        .await
        .expect("next request frame");
    assert_eq!(decoded.request_id(), Some(8));
    input
        .deactivate(8, identity)
        .await
        .expect("deactivate next");
    input.close().await;
    owner.await.expect("input owner");
    child.wait().await.expect("input process exit");
}

#[tokio::test]
async fn canceled_request_send_finishes_frame_and_preserves_reuse() {
    let (mut child, mut stdout, input, owner) = input_process(true);
    let identity = input_identity();
    let request = WorkerInputFrame::request(7, identity, None, upload(vec![u8::MAX; 1024 * 1024]));
    let request_input = input.clone();
    let send = tokio::spawn(async move { request_input.start_request(7, identity, request).await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    send.abort();
    assert!(send.await.expect_err("send task canceled").is_cancelled());

    let decoded: WorkerInputFrame<Upload> = read_required(&mut stdout)
        .await
        .expect("complete request frame");
    assert_eq!(decoded.request_id(), Some(7));
    assert!(decoded.bytes() == [u8::MAX; 1024 * 1024]);
    input
        .deactivate(7, identity)
        .await
        .expect("deactivate canceled caller request");

    let next = WorkerInputFrame::request(8, identity, None, upload(vec![2_u8]));
    input
        .start_request(8, identity, next)
        .await
        .expect("start next request");
    let decoded: WorkerInputFrame<Upload> = read_required(&mut stdout)
        .await
        .expect("next request frame");
    assert_eq!(decoded.request_id(), Some(8));
    input
        .deactivate(8, identity)
        .await
        .expect("deactivate next");
    input.close().await;
    owner.await.expect("input owner");
    child.wait().await.expect("input process exit");
}

#[tokio::test]
async fn canceled_control_send_finishes_frame_and_preserves_reuse() {
    let (mut child, mut stdout, input, owner) = input_process(false);
    let identity = input_identity();
    let request = WorkerInputFrame::request(7, identity, None, upload(vec![1_u8]));
    input
        .start_request(7, identity, request)
        .await
        .expect("start request");
    let _: WorkerInputFrame<Upload> = read_required(&mut stdout).await.expect("request frame");
    let (entered, release) = input.pause().await.expect("pause input owner");
    entered.await.expect("input owner paused");
    let control = WorkerRequestControl {
        request_id: 7,
        identity,
        input: input.clone(),
    };
    let send = tokio::spawn(async move { control.send(WorkerControlAction::ClientClosed).await });

    while input.commands.capacity() == WORKER_INPUT_CAPACITY {
        tokio::task::yield_now().await;
    }

    send.abort();
    assert!(send.await.expect_err("send task canceled").is_cancelled());
    release.send(()).expect("release input owner");

    let decoded: WorkerInputFrame<()> = read_required(&mut stdout)
        .await
        .expect("complete control frame");
    assert!(matches!(
        decoded,
        WorkerInputFrame::Control {
            request_id: 7,
            action: WorkerControlAction::ClientClosed,
            ..
        }
    ));
    input
        .deactivate(7, identity)
        .await
        .expect("deactivate request");

    let next = WorkerInputFrame::request(8, identity, None, upload(vec![2_u8]));
    input
        .start_request(8, identity, next)
        .await
        .expect("start next request");
    let decoded: WorkerInputFrame<Upload> = read_required(&mut stdout)
        .await
        .expect("next request frame");
    assert_eq!(decoded.request_id(), Some(8));
    input
        .deactivate(8, identity)
        .await
        .expect("deactivate next");
    input.close().await;
    owner.await.expect("input owner");
    child.wait().await.expect("input process exit");
}

fn framed(frame: &WorkerResponseFrame) -> Vec<u8> {
    let mut wire = Vec::new();
    ripht_php_protocol::write_frame(&mut wire, frame).expect("write frame");

    wire
}

/// A host request frame whose JSON trailing whitespace fills to `length`.
fn host_request_bytes(length: usize) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(&WorkerResponseFrame::HostRequest {
        request_id: 7,
        identity: input_identity(),
        call_id: 1,
        request: ripht_php_protocol::HostRequestKind::Status,
    })
    .expect("host request JSON");

    assert!(bytes.len() <= length, "the frame itself fits the limit");
    bytes.resize(length, b' ');

    [&(length as u32).to_be_bytes()[..], &[0; 4], &bytes].concat()
}

#[tokio::test]
async fn a_host_request_frame_is_bounded_by_its_own_limit() {
    let at_limit = host_request_bytes(HOST_REQUEST_FRAME_LIMIT);
    let frame = read_response_frame(&mut at_limit.as_slice())
        .await
        .expect("a frame at the limit is read");

    assert!(matches!(frame, WorkerResponseFrame::HostRequest { .. }));

    let over_limit = host_request_bytes(HOST_REQUEST_FRAME_LIMIT + 1);

    assert!(matches!(
        read_response_frame(&mut over_limit.as_slice()).await,
        Err(RuntimeError::Protocol(ProtocolError::FrameTooLarge {
            length,
            limit: HOST_REQUEST_FRAME_LIMIT,
        })) if length == HOST_REQUEST_FRAME_LIMIT + 1
    ));
}

#[tokio::test]
async fn a_host_call_is_bounded_with_its_payload() {
    let call = framed(&WorkerResponseFrame::HostCall {
        request_id: 7,
        identity: input_identity(),
        call_id: 1,
        name: "echo".to_string(),
        payload: vec![b'x'; HOST_CALL_FRAME_LIMIT],
        wait_ms: 1_000,
    });

    assert!(matches!(
        read_response_frame(&mut call.as_slice()).await,
        Err(RuntimeError::Protocol(ProtocolError::FrameTooLarge {
            limit: HOST_CALL_FRAME_LIMIT,
            ..
        }))
    ));
}

/// Linux resets the socket of a peer that exits with input unread, which
/// is how a template that fails before reading its init frame ends.
#[tokio::test]
async fn a_peer_that_exits_with_input_unread_ends_the_stream_after_its_frames() {
    let (host, peer) = std::os::unix::net::UnixStream::pair().expect("socket pair");
    std::io::Write::write_all(&mut &host, b"unread").expect("host message");
    std::io::Write::write_all(&mut &peer, b"\0\0\0\x06failed").expect("peer message");
    drop(peer);
    host.set_nonblocking(true).expect("nonblocking socket");
    let mut host = tokio::net::UnixStream::from_std(host).expect("tokio socket");

    assert_eq!(
        read_versioned_json(&mut host)
            .await
            .expect("the peer's message"),
        b"failed"
    );
    assert!(matches!(
        read_versioned_json(&mut host).await,
        Err(RuntimeError::UnexpectedEof)
    ));
}

#[tokio::test]
async fn only_a_host_request_has_the_small_frame_bound() {
    let body = framed(&WorkerResponseFrame::Body {
        request_id: 7,
        identity: input_identity(),
        bytes: vec![b'x'; 4 * HOST_REQUEST_FRAME_LIMIT],
    });

    assert!(matches!(
        read_response_frame(&mut body.as_slice()).await,
        Ok(WorkerResponseFrame::Body { .. })
    ));
}

/// The worker is a `tee` that repeats the frames the test writes onto its
/// stdin as its own response, and keeps every byte the host writes after
/// them in `sent`.
#[cfg(unix)]
#[tokio::test]
async fn a_host_request_without_a_port_is_refused_as_not_supported() {
    let temp = tempfile::TempDir::new().expect("temporary directory");
    let sent = temp.path().join("sent");
    let mut process = Command::new("/bin/sh");

    process
        .arg("-c")
        .arg(r#"exec tee "$0""#)
        .arg(&sent)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = process.spawn().expect("scripted worker");
    let pid = child.id().and_then(NonZeroU32::new).expect("worker pid");
    let identity = WorkerIdentity::new(0, NonZeroU64::MIN, pid);
    let request_id = 7;
    let mut script = Vec::new();

    for frame in [
        WorkerResponseFrame::HostRequest {
            request_id,
            identity,
            call_id: 1,
            request: ripht_php_protocol::HostRequestKind::Status,
        },
        WorkerResponseFrame::Head {
            request_id,
            identity,
            status: 200,
            headers: Vec::new(),
        },
        WorkerResponseFrame::ResponseEnd {
            request_id,
            identity,
        },
        WorkerResponseFrame::RequestDone {
            request_id,
            identity,
            report: ripht_php_protocol::WorkerExecutionReport::success(200),
        },
    ] {
        ripht_php_protocol::write_frame(&mut script, &frame).expect("scripted frame");
    }

    child
        .stdin
        .as_mut()
        .expect("worker stdin")
        .write_all(&script)
        .await
        .expect("script written");

    let command = WorkerCommand::new(PathBuf::from("/bin/sh")).expect("absolute command");
    let mut worker =
        ChildWorker::from_test_child(child, 0, NonZeroU64::MIN, &command).expect("worker");
    let (frames, mut forwarded) = mpsc::channel(8);
    let (_cancel, canceled) = watch::channel(None);

    worker
        .execute(
            request_id,
            (),
            true,
            tokio::time::Instant::now() + LIMIT,
            canceled,
            RequestSinks {
                frames,
                control: None,
                host_port: None,
                children_ready: |_| std::future::ready(()),
                observer: None,
            },
        )
        .await
        .expect("the request completes");
    worker.stop(LIMIT).await.expect("the worker stops");

    let mut kinds = Vec::new();

    while let Some(frame) = forwarded.recv().await {
        kinds.push(frame.kind());
    }

    assert_eq!(
        kinds,
        ["head", "response_end", "request_done"],
        "the host request is not forwarded"
    );

    let written = std::fs::read(&sent).expect("bytes the host wrote");
    let mut host_frames = &written[script.len()..];
    let mut replies = Vec::new();

    while let Some(frame) = ripht_php_protocol::read_frame::<WorkerInputFrame<()>>(&mut host_frames)
        .expect("a frame the host wrote")
    {
        if let WorkerInputFrame::HostReply {
            call_id, decision, ..
        } = frame
        {
            replies.push((call_id, decision));
        }
    }

    assert_eq!(
        replies,
        [(
            1,
            HostDecision::Refused {
                reason: HostRefusal::NotSupported
            }
        )]
    );
}

/// A live worker, and the output the test writes for it.
fn scripted_worker() -> (ChildWorker, tokio::io::DuplexStream) {
    let child = Command::new("/bin/sleep")
        .arg("30")
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("sleep process");
    let command = WorkerCommand::new(PathBuf::from("/bin/sleep")).expect("absolute command");
    let mut worker =
        ChildWorker::from_test_child(child, 0, NonZeroU64::MIN, &command).expect("worker");
    let (output, stdout) = tokio::io::duplex(64 * 1024);
    worker.stdout = Box::new(stdout);

    (worker, output)
}

fn children_ready_frame(worker: &ChildWorker, count: u32) -> Vec<u8> {
    let report = WorkerResponseFrame::ChildrenReady {
        identity: worker.identity(),
        count,
    };

    framed(&report)
}

/// Polls for the worker's next event once, and cancels the wait.
async fn cancel_next_event(worker: &mut ChildWorker) {
    tokio::select! {
        biased;
        _ = worker.next_event() => panic!("no event is due"),
        () = std::future::ready(()) => {}
    }
}

#[tokio::test]
async fn a_canceled_wait_keeps_the_part_of_a_report_it_read() {
    let (mut worker, mut output) = scripted_worker();

    for (children, cut) in [(1, 2), (2, 4), (3, 8), (4, 20)] {
        let report = children_ready_frame(&worker, children);
        output.write_all(&report[..cut]).await.expect("first part");
        cancel_next_event(&mut worker).await;
        output.write_all(&report[cut..]).await.expect("the rest");

        assert!(matches!(
            worker.next_event().await.expect("the report"),
            IdleEvent::ChildrenReady(reported) if reported == children
        ));
    }
}

fn payload_frame() -> Vec<u8> {
    framed(&WorkerResponseFrame::Body {
        request_id: 7,
        identity: input_identity(),
        bytes: b"payload".to_vec(),
    })
}

/// The cuts fall in both lengths, the JSON and the bytes.
#[tokio::test]
async fn a_canceled_read_goes_on_where_it_stopped() {
    let wire = payload_frame();

    for cut in 1..wire.len() {
        let (mut output, mut stdout) = tokio::io::duplex(wire.len());
        let mut frame = PartialFrame::default();
        output.write_all(&wire[..cut]).await.expect("first part");
        tokio::select! {
            biased;
            _ = frame.read(&mut stdout) => panic!("the frame is not whole"),
            () = std::future::ready(()) => {}
        }
        output.write_all(&wire[cut..]).await.expect("the rest");
        drop(output);

        let parts = frame.read(&mut stdout).await.expect("the whole frame");
        assert!(
            matches!(
                decode_response_frame(parts),
                Ok(WorkerResponseFrame::Body { bytes, .. }) if bytes == b"payload"
            ),
            "canceled after {cut} bytes"
        );
    }
}

#[tokio::test]
async fn a_frame_that_ends_early_is_an_error_at_every_byte() {
    let wire = payload_frame();

    for cut in 0..wire.len() {
        assert!(
            matches!(
                read_response_frame(&mut &wire[..cut]).await,
                Err(RuntimeError::UnexpectedEof)
            ),
            "after {cut} bytes"
        );
    }
}

/// Nothing follows the lengths here, so reading on would report the end of the
/// stream instead of the limit.
#[tokio::test]
async fn lengths_over_the_limit_are_refused_before_the_frame_is_read() {
    let limit = DEFAULT_FRAME_LIMIT as u32;

    for (json, bytes) in [
        (limit + 1, 0),
        (0, limit + 1),
        (limit, 1),
        (u32::MAX, u32::MAX),
    ] {
        let lengths = [json.to_be_bytes(), bytes.to_be_bytes()];

        assert!(
            matches!(
                read_response_frame(&mut lengths.as_flattened()).await,
                Err(RuntimeError::Protocol(ProtocolError::FrameTooLarge {
                    limit: DEFAULT_FRAME_LIMIT,
                    ..
                }))
            ),
            "{json} bytes of JSON and {bytes} after it"
        );
    }
    assert!(matches!(
        read_versioned_json(&mut (limit + 1).to_be_bytes().as_slice()).await,
        Err(RuntimeError::Protocol(ProtocolError::FrameTooLarge {
            limit: DEFAULT_FRAME_LIMIT,
            ..
        }))
    ));
}

/// The report starts while the worker is idle and ends during its request.
#[tokio::test]
async fn a_request_delivers_a_report_that_a_canceled_wait_began_to_read() {
    let (mut worker, mut output) = scripted_worker();
    let (request_id, identity) = (7, worker.identity());
    let report = children_ready_frame(&worker, 3);
    output.write_all(&report[..10]).await.expect("first part");
    cancel_next_event(&mut worker).await;
    let mut rest = report[10..].to_vec();
    for frame in [
        WorkerResponseFrame::Head {
            request_id,
            identity,
            status: 200,
            headers: Vec::new(),
        },
        WorkerResponseFrame::ResponseEnd {
            request_id,
            identity,
        },
        WorkerResponseFrame::RequestDone {
            request_id,
            identity,
            report: ripht_php_protocol::WorkerExecutionReport::success(200),
        },
    ] {
        ripht_php_protocol::write_frame(&mut rest, &frame).expect("scripted frame");
    }
    output.write_all(&rest).await.expect("the rest");

    let (frames, mut forwarded) = mpsc::channel(8);
    let (_cancel, canceled) = watch::channel(None);
    let reported = std::sync::Mutex::new(Vec::new());
    worker
        .execute(
            request_id,
            (),
            true,
            tokio::time::Instant::now() + LIMIT,
            canceled,
            RequestSinks {
                frames,
                control: None,
                host_port: None,
                children_ready: |children| {
                    reported.lock().expect("reports").push(children);
                    std::future::ready(())
                },
                observer: None,
            },
        )
        .await
        .expect("the request completes");

    assert_eq!(*reported.lock().expect("reports"), [3]);
    let mut kinds = Vec::new();
    while let Some(frame) = forwarded.recv().await {
        kinds.push(frame.kind());
    }
    assert_eq!(kinds, ["head", "response_end", "request_done"]);
}

/// This worker sends no response, so a request it gets ends at the deadline.
#[tokio::test]
async fn a_request_whose_client_left_already_is_not_sent_to_the_worker() {
    let (mut worker, _output) = scripted_worker();
    let (frames, client) = mpsc::channel(8);
    let (_cancel, canceled) = watch::channel(None);
    drop(client);

    worker
        .execute(
            7,
            (),
            true,
            tokio::time::Instant::now() + LIMIT,
            canceled,
            RequestSinks {
                frames,
                control: None,
                host_port: None,
                children_ready: |_| std::future::ready(()),
                observer: None,
            },
        )
        .await
        .expect("nothing to run");
}

/// The client leaves once its request was sent, before the host has the control
/// of the request.
#[tokio::test]
async fn a_worker_finishes_the_request_of_a_client_that_left_before_its_control() {
    let (mut worker, mut output) = scripted_worker();
    let (request_id, identity) = (7, worker.identity());
    for frame in [
        WorkerResponseFrame::Head {
            request_id,
            identity,
            status: 200,
            headers: Vec::new(),
        },
        WorkerResponseFrame::ResponseEnd {
            request_id,
            identity,
        },
        WorkerResponseFrame::RequestDone {
            request_id,
            identity,
            report: ripht_php_protocol::WorkerExecutionReport::success(200),
        },
    ] {
        output.write_all(&framed(&frame)).await.expect("frame");
    }
    let (frames, _forwarded) = mpsc::channel(8);
    let (control, client) = oneshot::channel();
    let (_cancel, canceled) = watch::channel(None);
    drop(client);

    worker
        .execute(
            request_id,
            (),
            true,
            tokio::time::Instant::now() + LIMIT,
            canceled,
            RequestSinks {
                frames,
                control: Some(control),
                host_port: None,
                children_ready: |_| std::future::ready(()),
                observer: None,
            },
        )
        .await
        .expect("the request completes");
}

/// The client leaves while the frames wait for it.
#[tokio::test]
async fn a_request_records_what_php_reported_to_a_client_that_left() {
    let (mut worker, mut output) = scripted_worker();
    let (request_id, identity) = (7, worker.identity());
    for frame in [
        WorkerResponseFrame::Head {
            request_id,
            identity,
            status: 500,
            headers: Vec::new(),
        },
        WorkerResponseFrame::ResponseEnd {
            request_id,
            identity,
        },
        WorkerResponseFrame::RequestDone {
            request_id,
            identity,
            report: ripht_php_protocol::WorkerExecutionReport {
                messages_left_out: 3,
                ..ripht_php_protocol::WorkerExecutionReport::success(500)
            },
        },
    ] {
        output.write_all(&framed(&frame)).await.expect("frame");
    }
    let (request, ()) = axum::http::Request::new(()).into_parts();
    let (facts, mut published) =
        fact_channel(NonZeroUsize::new(8).expect("capacity")).expect("facts");
    let drain = Drain::new(MaintenanceWake::channel().0);
    let observer = AccessObserver::new(
        RequestId::new(request_id).expect("request ID"),
        &request,
        facts,
        drain.expect_record(),
    );
    let (frames, client) = mpsc::channel(8);
    let (_cancel, canceled) = watch::channel(None);

    worker
        .execute(
            request_id,
            (),
            true,
            tokio::time::Instant::now() + LIMIT,
            canceled,
            RequestSinks {
                frames,
                control: None,
                host_port: None,
                children_ready: |_| std::future::ready(()),
                observer: Some(&observer),
            },
        )
        .await
        .expect("the request completes");
    assert_eq!(client.len(), 3, "the frames wait");
    drop((client, observer));

    let Ok(HostFact::RequestCompleted(completion)) = published.try_receive() else {
        panic!("no completion");
    };
    assert_eq!(completion.status_code, 499);
    assert_eq!(completion.outcome, RequestOutcome::ClientClosed);
    let report = completion.php.expect("PHP's report");
    assert_eq!(report.messages_left_out, 3);
}

/// The call ends only once the report was delivered.
#[tokio::test]
async fn a_report_during_a_host_call_is_delivered_at_once() {
    let (mut worker, mut output) = scripted_worker();
    let (request_id, identity) = (7, worker.identity());
    worker
        .input
        .start_request(
            request_id,
            identity,
            WorkerInputFrame::request(request_id, identity, None, ()),
        )
        .await
        .expect("the request starts");
    let reply_to = HostCallReplyTo {
        request_id,
        identity,
        call_id: 1,
    };
    let after_reply = WorkerResponseFrame::Flush {
        request_id,
        identity,
    };
    output
        .write_all(&children_ready_frame(&worker, 3))
        .await
        .expect("report");
    let delivered = tokio::sync::Notify::new();
    let call = async {
        delivered.notified().await;
        output
            .write_all(&framed(&after_reply))
            .await
            .expect("frame after the reply");

        HostCallResult::Ok {
            payload: Vec::new(),
        }
    };

    let read = tokio::time::timeout(
        Duration::from_secs(10),
        host_call_exchange(
            call,
            &mut worker.stdout,
            &worker.input,
            reply_to,
            &|children| {
                assert_eq!(children, 3);
                delivered.notify_one();

                std::future::ready(())
            },
        ),
    )
    .await
    .expect("the report ends the call")
    .expect("the exchange");

    let kinds: Vec<_> = read.iter().map(WorkerResponseFrame::kind).collect();
    assert_eq!(kinds, ["flush"]);
}

#[tokio::test]
async fn a_response_frame_from_an_idle_worker_is_a_protocol_error() {
    let (mut worker, mut output) = scripted_worker();
    let flush = WorkerResponseFrame::Flush {
        request_id: 7,
        identity: worker.identity(),
    };
    output.write_all(&framed(&flush)).await.expect("flush");

    assert!(matches!(
        worker.next_event().await,
        Err(RuntimeError::Protocol(ProtocolError::FrameOrder {
            expected: "children_ready",
            actual: "flush",
        }))
    ));
}

#[tokio::test]
async fn a_children_report_that_names_another_worker_is_a_protocol_error() {
    let (mut worker, mut output) = scripted_worker();
    let identity = worker.identity();
    let other = WorkerIdentity::new(
        identity.slot_id() + 1,
        identity.generation(),
        identity.pid(),
    );
    let report = WorkerResponseFrame::ChildrenReady {
        identity: other,
        count: 3,
    };
    output.write_all(&framed(&report)).await.expect("report");

    assert!(matches!(
        worker.next_event().await,
        Err(RuntimeError::Protocol(_))
    ));
}

#[tokio::test]
async fn an_idle_worker_that_closed_its_output_is_waited_for() {
    let (mut worker, output) = scripted_worker();
    drop(output);
    cancel_next_event(&mut worker).await;
    let WorkerProcess::Exec(child) = &mut worker.child else {
        unreachable!("the scripted worker is executed");
    };
    child.start_kill().expect("end the worker");

    assert!(matches!(
        worker.next_event().await.expect("the exit"),
        IdleEvent::Exited(status) if !status.success()
    ));
}

#[test]
fn a_frame_is_written_from_where_its_bytes_are() {
    let content = b"the body".to_vec();
    let received_at = content.as_ptr();

    let frame = EncodedFrame::new(upload(content), DEFAULT_FRAME_LIMIT).expect("frame");

    assert_eq!(frame.bytes, b"the body");
    assert_eq!(frame.bytes.as_ptr(), received_at, "the bytes were copied");
}

#[test]
fn the_largest_host_reply_fits_its_frame_limit() {
    let mut workers = ripht_php_protocol::HostWorkerCounts::default();
    workers.starting = u32::MAX;
    workers.idle = u32::MAX;
    workers.leased = u32::MAX;
    workers.draining = u32::MAX;
    workers.stopping = u32::MAX;
    workers.unavailable = u32::MAX;
    workers.dead = u32::MAX;
    let maximum = HostDecision::Status(ripht_php_protocol::HostStatusFacts {
        phase: ripht_php_protocol::HostPhase::Canceling,
        admits_work: false,
        queued: u32::MAX,
        workers,
        background_failures: u32::MAX,
    });
    encode_host_reply(
        u64::MAX,
        WorkerIdentity::new(u32::MAX, NonZeroU64::MAX, NonZeroU32::MAX),
        u64::MAX,
        maximum,
    )
    .expect("the largest reply fits");
}

#[tokio::test]
async fn a_host_reply_reaches_only_the_active_request() {
    let (mut child, mut stdout, input, owner) = input_process(false);
    let identity = input_identity();
    let request = WorkerInputFrame::request(7, identity, None, upload(vec![1_u8]));

    input
        .start_request(7, identity, request)
        .await
        .expect("start request");
    let _: WorkerInputFrame<Upload> = read_required(&mut stdout).await.expect("request frame");

    input
        .host_reply(
            7,
            identity,
            encode_host_reply(7, identity, 3, HostDecision::Accepted).expect("encoded reply"),
        )
        .await
        .expect("reply to the active request");

    let reply: WorkerInputFrame<()> = read_required(&mut stdout).await.expect("reply frame");

    assert!(matches!(
        reply,
        WorkerInputFrame::HostReply {
            request_id: 7,
            call_id: 3,
            decision: HostDecision::Accepted,
            ..
        }
    ));

    let stale = WorkerIdentity::new(0, NonZeroU64::new(2).expect("generation"), NonZeroU32::MIN);

    assert!(matches!(
        input
            .host_reply(
                8,
                identity,
                encode_host_reply(8, identity, 4, HostDecision::Accepted).expect("encoded reply")
            )
            .await,
        Err(RuntimeError::RequestControlInactive)
    ));
    assert!(matches!(
        input
            .host_reply(
                7,
                stale,
                encode_host_reply(7, stale, 4, HostDecision::Accepted).expect("encoded reply")
            )
            .await,
        Err(RuntimeError::RequestControlInactive)
    ));

    input
        .deactivate(7, identity)
        .await
        .expect("deactivate request");

    assert!(matches!(
        input
            .host_reply(
                7,
                identity,
                encode_host_reply(7, identity, 4, HostDecision::Accepted).expect("encoded reply")
            )
            .await,
        Err(RuntimeError::RequestControlInactive)
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), stdout.read_u8())
            .await
            .is_err(),
        "a refused reply emitted bytes"
    );

    input.close().await;
    owner.await.expect("input owner");
    child.wait().await.expect("input process exit");
}

#[tokio::test]
async fn a_start_that_fails_names_the_missing_program_or_directory() {
    let missing = "No such file or directory (os error 2)";
    let program = WorkerCommand::new(PathBuf::from("/ripht/missing-worker")).expect("command");
    let directory = WorkerCommand::new(PathBuf::from("/bin/sleep"))
        .expect("command")
        .current_dir(PathBuf::from("/ripht/missing-app"));
    let forked = program
        .clone()
        .fork_from(Arc::new(WorkerTemplate::default()));

    for (command, expected) in [
        (program, "cannot run /ripht/missing-worker: "),
        (forked, "cannot run /ripht/missing-worker: "),
        (directory, "cannot run /bin/sleep in /ripht/missing-app: "),
    ] {
        let started = ChildWorker::spawn(
            &command,
            0,
            NonZeroU64::MIN,
            (),
            Duration::from_secs(10),
            std::future::pending(),
        )
        .await;
        let Err(failure) = started else {
            panic!("{expected} a worker started")
        };

        assert_eq!(
            failure.into_parts().0.to_string(),
            format!("{expected}{missing}")
        );
    }
}

#[tokio::test]
async fn spawn_failure_returns_exact_live_child_without_inline_cleanup() {
    let faults = ProcessFaultControl::default();
    faults.fail_persistently(false, true, true);
    let command = WorkerCommand::new(PathBuf::from("/bin/sleep"))
        .expect("absolute command")
        .arg("30")
        .with_process_fault_control(&faults);

    let failure = match ChildWorker::spawn(
        &command,
        0,
        NonZeroU64::MIN,
        (),
        Duration::from_millis(20),
        std::future::pending(),
    )
    .await
    {
        Ok(_) => panic!("sleep never emits a worker handshake"),
        Err(failure) => failure,
    };
    assert_eq!(faults.wait_attempts(), 0);
    let (error, retained) = failure.into_parts();
    assert!(matches!(error, RuntimeError::StartupTimeout));
    let mut retained = retained.expect("supervisor receives exact child ownership");
    assert!(retained.identity().is_some());
    assert!(retained.is_live());
    assert!(matches!(
        retained.stop().await,
        Err(RuntimeError::SpawnCleanup(_))
    ));
    assert!(retained.is_live());

    faults.release();
    retained.stop().await.expect("released cleanup reaps child");
    assert!(!retained.is_live());
}

#[tokio::test]
async fn failed_spawn_cleanup_failure_retains_child_for_exact_retry() {
    let command = WorkerCommand::new(PathBuf::from("/bin/sleep"))
        .expect("absolute command")
        .arg("30")
        .with_process_failures(0, 1, 1);
    let mut process = Command::new(&command.program);
    process
        .args(&command.args)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let child = process.spawn().expect("sleep process");
    let mut retained = FailedSpawnChild {
        identity: child
            .id()
            .and_then(NonZeroU32::new)
            .map(|pid| WorkerIdentity::new(0, NonZeroU64::MIN, pid)),
        child: WorkerProcess::Exec(child),
        live: true,
        process_faults: command.process_faults.clone(),
        descendants: WorkerDescendants::default(),
    };

    assert!(matches!(
        retained.stop().await,
        Err(RuntimeError::SpawnCleanup(_))
    ));
    assert!(retained.is_live());
    retained.stop().await.expect("retry reaps exact child");
    assert!(!retained.is_live());
}

/// Builds a live child whose input writer task is parked, so `close_input`
/// cannot complete until the returned sender releases it.
async fn parked_input_worker(faults: &ProcessFaultControl) -> (ChildWorker, oneshot::Sender<()>) {
    let mut process = Command::new("/bin/sleep");
    process
        .arg("30")
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = process.spawn().expect("sleep process");
    let stdin = child.stdin.take().expect("worker stdin");
    let stdout = child.stdout.take().expect("worker stdout");
    let (input, input_owner) = WorkerInputWriter::spawn(stdin);
    let (entered, release) = input.pause().await.expect("park input writer");
    entered.await.expect("input writer parked");
    let pid = child.id().and_then(NonZeroU32::new).expect("worker pid");

    (
        ChildWorker {
            identity: WorkerIdentity::new(0, NonZeroU64::MIN, pid),
            child: WorkerProcess::Exec(child),
            input,
            input_owner: Some(input_owner),
            stdout: Box::new(stdout),
            partial_frame: PartialFrame::default(),
            exit_status: None,
            process_faults: faults.0.clone(),
            descendants: WorkerDescendants::default(),
            trace_state: Arc::new(Mutex::new(None)),
        },
        release,
    )
}

#[tokio::test]
async fn zero_grace_stop_kills_before_awaiting_the_parked_input_writer() {
    let faults = ProcessFaultControl::default();
    let (mut worker, release) = parked_input_worker(&faults).await;
    let kill_block = faults.block_next_kill();
    let stop = tokio::spawn(async move { worker.stop(Duration::ZERO).await });

    tokio::time::timeout(LIMIT, kill_block.wait_until_blocked())
        .await
        .expect("zero-grace stop must signal before it awaits the input writer");

    kill_block.release();
    release.send(()).expect("release input writer");
    tokio::time::timeout(LIMIT, stop)
        .await
        .expect("zero-grace stop completes")
        .expect("stop task")
        .expect("zero-grace stop reaps the exact child");
}

#[tokio::test]
async fn graceful_stop_deadline_includes_a_parked_input_writer() {
    let faults = ProcessFaultControl::default();
    let (mut worker, release) = parked_input_worker(&faults).await;
    let kill_block = faults.block_next_kill();
    let grace = Duration::from_millis(50);
    let stop = tokio::spawn(async move { worker.stop(grace).await });

    tokio::time::timeout(LIMIT, kill_block.wait_until_blocked())
        .await
        .expect("the same graceful deadline interrupts input closure");
    kill_block.release();
    release.send(()).expect("release input writer");
    tokio::time::timeout(LIMIT, stop)
        .await
        .expect("graceful stop completes")
        .expect("stop task")
        .expect("graceful stop reaps the exact child");
}

/// How long a poll may wait on something the operating system does
/// asynchronously: a shell reaching its fork, or a killed process leaving
/// the table. Every wait here is a fixed number of short sleeps rather than
/// a deadline, so a hung fixture fails the test instead of the suite.
const PROCESS_POLL_ATTEMPTS: usize = 400;
const PROCESS_POLL_DELAY: Duration = Duration::from_millis(50);

/// Builds a live worker that forks a grandchild and never reaps it.
///
/// This is the shape the direct-child teardown misses: the shell does not
/// `exec`, so the `sleep` is a second process that reparents to init the
/// moment the shell dies.
fn forking_worker() -> ChildWorker {
    let mut process = Command::new("/bin/sh");
    process
        .arg("-c")
        .arg("sleep 30 & wait")
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = process.spawn().expect("forking shell");
    let stdin = child.stdin.take().expect("worker stdin");
    let stdout = child.stdout.take().expect("worker stdout");
    let (input, input_owner) = WorkerInputWriter::spawn(stdin);
    let pid = child.id().and_then(NonZeroU32::new).expect("worker pid");

    ChildWorker {
        identity: WorkerIdentity::new(0, NonZeroU64::MIN, pid),
        child: WorkerProcess::Exec(child),
        input,
        input_owner: Some(input_owner),
        stdout: Box::new(stdout),
        partial_frame: PartialFrame::default(),
        exit_status: None,
        process_faults: ProcessFaults::default(),
        descendants: WorkerDescendants::of(pid),
        trace_state: Arc::new(Mutex::new(None)),
    }
}

fn retained_descendant(worker: &ChildWorker) -> Option<ProcessIdentity> {
    worker
        .descendants
        .topology
        .as_ref()?
        .matching()
        .expect("revalidate retained members")
        .into_iter()
        .find(|member| member.pid() != worker.identity.pid())
}

/// Reads the worker's tree until the fork it started shows up.
async fn awaited_descendant(worker: &mut ChildWorker) -> ProcessIdentity {
    for _ in 0..PROCESS_POLL_ATTEMPTS {
        worker.read_descendants().await;
        if let Some(descendant) = retained_descendant(worker) {
            return descendant;
        }
        tokio::time::sleep(PROCESS_POLL_DELAY).await;
    }

    panic!("the forking worker never produced an observable descendant");
}

async fn assert_descendant_is_gone(descendant: ProcessIdentity) {
    for _ in 0..PROCESS_POLL_ATTEMPTS {
        if !descendant
            .is_current()
            .expect("revalidate descendant identity")
        {
            return;
        }
        tokio::time::sleep(PROCESS_POLL_DELAY).await;
    }

    panic!("descendant {descendant} outlived the worker that started it");
}

#[tokio::test]
async fn a_fork_taken_after_worker_start_joins_the_retained_set() {
    let mut worker = forking_worker();
    let descendant = awaited_descendant(&mut worker).await;

    assert_ne!(descendant.pid(), worker.identity.pid());
    assert!(
        worker
            .descendants
            .topology
            .as_ref()
            .expect("retained topology")
            .contains_captured(descendant.pid().get())
    );

    // A read taken once the root is gone must not forget what was read
    // while it was alive. That is the whole ordering contract: the set is
    // built ahead of teardown precisely because it cannot be rebuilt after
    // one, and a read that races the worker's death must degrade to a
    // no-op rather than to an empty set.
    worker
        .stop(Duration::ZERO)
        .await
        .expect("forced stop reaps the worker");
    worker.read_descendants().await;

    assert!(
        worker
            .descendants
            .topology
            .as_ref()
            .expect("retained topology")
            .contains_captured(descendant.pid().get())
    );

    drop(worker);
    assert_descendant_is_gone(descendant).await;
}

#[tokio::test]
async fn a_graceful_stop_reaps_the_fork_the_worker_left() {
    let mut worker = forking_worker();
    let descendant = awaited_descendant(&mut worker).await;

    worker
        .stop(Duration::from_millis(50))
        .await
        .expect("graceful stop reaps the worker");
    drop(worker);

    assert_descendant_is_gone(descendant).await;
}

#[tokio::test]
async fn a_forced_stop_reaps_the_fork_the_worker_left() {
    let mut worker = forking_worker();
    let descendant = awaited_descendant(&mut worker).await;

    worker
        .stop(Duration::ZERO)
        .await
        .expect("forced stop reaps the worker");
    drop(worker);

    assert_descendant_is_gone(descendant).await;
}

#[tokio::test]
async fn a_worker_that_dies_unasked_leaves_no_fork_behind() {
    let mut worker = forking_worker();
    let descendant = awaited_descendant(&mut worker).await;

    // Nothing asks this worker to stop, so no teardown read runs and the
    // reap has only what was read while the worker was serving.
    let WorkerProcess::Exec(child) = &mut worker.child else {
        unreachable!("the forking shell is executed");
    };
    child.start_kill().expect("crash the worker");
    worker.wait().await.expect("observe the worker exit");
    drop(worker);

    assert_descendant_is_gone(descendant).await;
}

/// The worker is recorded with another start token than the shell that has its
/// PID, as after the operating system reused the PID.
#[tokio::test]
async fn a_reused_pid_never_costs_another_program_its_children() {
    let mut worker = forking_worker();
    let child = awaited_descendant(&mut worker).await;
    let program = ProcessIdentity::read(worker.identity.pid().get())
        .expect("read the program")
        .expect("running program");
    let ended_worker = ProcessIdentity::from_start_token(
        program.pid().get(),
        program.start_token().wrapping_add(1),
    )
    .expect("identity of the ended worker");
    worker.descendants.topology = Some(ProcessTopology::rooted_at(ended_worker));

    worker.read_descendants().await;
    let running_members = worker
        .descendants
        .topology
        .take()
        .expect("the ended worker's tree")
        .matching()
        .expect("revalidate the members");
    drop(worker);
    let refused = ProcessTopology::rooted_at(child).signal_all(ProcessSignal::Kill);

    assert!(refused.is_empty(), "{refused:?}");
    assert_eq!(running_members, [], "the host would end these");
}

#[tokio::test]
async fn a_live_workers_tree_is_read_at_most_once_per_interval() {
    let mut worker = forking_worker();

    assert!(
        worker.is_descendant_read_due(),
        "a worker whose tree was never read is due immediately"
    );
    worker.read_descendants().await;
    assert!(
        !worker.is_descendant_read_due(),
        "a just-read tree must not cost a second census on the next request"
    );

    worker
        .stop(Duration::ZERO)
        .await
        .expect("forced stop reaps the worker");
    assert!(
        !worker.is_descendant_read_due(),
        "a dead worker is never worth another census"
    );
}

fn startup_failure(pid: u32, startup_failure: String) -> Vec<u8> {
    let mut frame = Vec::new();
    ripht_php_protocol::write_versioned_frame(
        &mut frame,
        &WorkerStartupFailed {
            protocol: ripht_php_protocol::PROTOCOL_VERSION,
            identity: WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::new(pid).expect("pid")),
            startup_failure,
        },
    )
    .expect("startup failure frame");
    frame
}

#[tokio::test]
async fn a_startup_failure_sent_for_the_handshake_names_the_worker_error() {
    let expected = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::new(42).expect("pid"));
    let frame = startup_failure(
        42,
        "PHP does not know the INI directive \"memory_limt\"".into(),
    );

    let error = read_handshake(&mut frame.as_slice(), expected)
        .await
        .expect_err("a startup failure is not a handshake");

    assert!(
        matches!(&error, RuntimeError::WorkerStartupFailed(text) if text.contains("memory_limt")),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "PHP worker failed to start: PHP does not know the INI directive \"memory_limt\""
    );
}

#[tokio::test]
async fn a_startup_failure_from_another_process_is_a_protocol_error() {
    let expected = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::new(42).expect("pid"));
    let frame = startup_failure(7, "refused".into());

    let error = read_handshake(&mut frame.as_slice(), expected)
        .await
        .expect_err("another process's failure");

    assert!(
        matches!(
            error,
            RuntimeError::Protocol(ProtocolError::WorkerIdentity { .. })
        ),
        "{error:?}"
    );
}

/// Version 11 names a field `extensions` that version 12 does not have.
#[tokio::test]
async fn the_answer_of_a_worker_on_version_11_names_both_versions() {
    let expected = WorkerIdentity::new(0, NonZeroU64::MIN, NonZeroU32::new(42).expect("pid"));
    let ready =
        br#"{"protocol":11,"identity":{"slot_id":0,"generation":1,"pid":42},"extensions":""}"#;
    let wire = [&(ready.len() as u32).to_be_bytes()[..], ready].concat();

    let error = read_handshake(&mut wire.as_slice(), expected)
        .await
        .expect_err("another version");

    assert!(
        error
            .to_string()
            .contains("worker protocol version 11 does not match 12"),
        "{error}"
    );
}

#[test]
fn a_long_startup_failure_prints_bounded_and_keeps_the_whole_text() {
    let text = "x".repeat(STARTUP_FAILURE_DISPLAY_LEN + 10);
    let error = RuntimeError::WorkerStartupFailed(text.clone());

    assert_eq!(
        error.to_string(),
        format!(
            "PHP worker failed to start: {}...",
            "x".repeat(STARTUP_FAILURE_DISPLAY_LEN)
        )
    );
    assert!(matches!(&error, RuntimeError::WorkerStartupFailed(kept) if *kept == text));
}

#[test]
fn an_extension_mismatch_prints_a_bounded_fingerprint_and_keeps_the_whole_one() {
    let reported = "x".repeat(4096);
    let error = RuntimeError::ExtensionMismatch {
        expected: "hello@1.0.0".to_string(),
        actual: reported.clone(),
    };
    let text = error.to_string();

    assert_eq!(
        text,
        format!(
            "worker extension mismatch: expected \"hello@1.0.0\", reported \"{}...\"",
            "x".repeat(FINGERPRINT_DISPLAY_LEN)
        )
    );
    assert!(
        matches!(&error, RuntimeError::ExtensionMismatch { actual, .. } if *actual == reported),
        "the error still holds the string the worker reported"
    );
}

#[test]
fn a_fingerprint_at_the_display_length_is_printed_whole() {
    let at_length = "y".repeat(FINGERPRINT_DISPLAY_LEN);

    assert_eq!(shortened(&at_length), at_length);
    assert_eq!(
        shortened(&format!("{at_length}z")),
        format!("{at_length}...")
    );
}

#[test]
fn shortening_never_splits_a_multibyte_character() {
    let wide = "é".repeat(FINGERPRINT_DISPLAY_LEN + 1);

    assert_eq!(
        shortened(&wide),
        format!("{}...", "é".repeat(FINGERPRINT_DISPLAY_LEN))
    );
}
