use std::io::{self, Write};
use std::num::{NonZeroU32, NonZeroUsize};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ripht_host::{
    DynamicRequest, HostRouterConfig, HostRuntime, PhpRequestPayload, PhpResponseEvent, PoolConfig,
    ResolverConfig, RestartPolicy, RuntimeAdapter, RuntimeError, ServeMode, ServeResolver,
    ServerBuilder, ShutdownRequest, SymlinkPolicy, WorkerCommand, WorkerCount, host_router,
    project_request, serve_router,
};
use ripht_php_sapi::{
    AbortReason, Engine, ExecutionControl, ExecutionOptions, ExecutionReport, ResponseHeader,
    ResponseSink, SapiConfig, SinkResult,
};
use ripht_php_worker::{
    PhpRequestFrame, PhpWorker, ShutdownRelay, WorkerAbortReason, WorkerControlAction,
    WorkerEngine, WorkerExecutionReport, WorkerIdentity, WorkerInputFrame, WorkerResponseFrame,
    WorkerRuntimeIdentity, WorkerRuntimeIdentityError, read_frame, write_frame,
};
use ripht_php_worker::{
    WorkerInput, WorkerResponseError, WorkerResponseSession, execution_context,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;

#[derive(Clone, Deserialize, Serialize)]
struct TestInit {
    application: String,
}

struct PhpAdapter {
    status: Option<u16>,
    body: Vec<u8>,
}

impl RuntimeAdapter<DynamicRequest> for PhpAdapter {
    type Payload = PhpRequestPayload;
    type Response = (http::StatusCode, Vec<u8>);

    fn project(&mut self, request: DynamicRequest) -> Result<Self::Payload, RuntimeError> {
        project_request(request).map_err(Into::into)
    }

    fn emit(&mut self, frame: &PhpResponseEvent) -> Result<(), RuntimeError> {
        match frame {
            PhpResponseEvent::Head { status, .. } => self.status = Some(*status),
            PhpResponseEvent::Body { bytes } => self.body.extend_from_slice(bytes),
            _ => {}
        }

        Ok(())
    }

    fn finish(self) -> Result<Self::Response, RuntimeError> {
        let status = http::StatusCode::from_u16(self.status.unwrap_or(500))
            .map_err(|error| RuntimeError::Io(std::io::Error::other(error)))?;

        Ok((status, self.body))
    }
}

pub(super) fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().nth(1).as_deref() == Some("--worker") {
        return worker();
    }

    const MANUAL_CASE_COUNT: usize = 6;

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let mut completed_cases = 0;

            verify_bidirectional_execution_control()?;
            completed_cases += 1;

            verify_worker_response_bridge()?;
            completed_cases += 1;

            verify_dynamic_shutdown_relay_bridge()?;
            completed_cases += 1;

            verify_pre_execution_completion()?;
            completed_cases += 1;

            real_php_request_mapping().await?;
            completed_cases += 1;

            php_files_run_by_every_name().await?;
            completed_cases += 1;

            if completed_cases != MANUAL_CASE_COUNT {
                return Err(io::Error::other(format!(
                    "request_map completed {completed_cases} of {MANUAL_CASE_COUNT} manual cases"
                ))
                .into());
            }

            eprintln!("request_map: {completed_cases} manual cases passed");

            Ok(())
        })
}

fn verify_worker_response_bridge() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempdir()?;
    let early = temp.path().join("early.php");
    let controlled = temp.path().join("controlled.php");
    let limited = temp.path().join("limited.php");
    std::fs::write(
        &early,
        r#"<?php
header('X-Order: first', false);
header('X-Order: second', false);
echo 'before';
fastcgi_finish_request();
header('X-Late: no');
echo 'late';
"#,
    )?;
    std::fs::write(&controlled, "<?php echo 'closed';")?;
    std::fs::write(&limited, "<?php echo 'too-large';")?;

    let frames = execute_response_probe(&early, ExecutionOptions::default(), None)?;
    assert!(matches!(
        &frames[..],
        [
            WorkerResponseFrame::Head { status: 200, headers, shutdown: None, .. },
            WorkerResponseFrame::Body { bytes, .. },
            WorkerResponseFrame::ResponseEnd { shutdown: None, .. },
            WorkerResponseFrame::RequestDone { report, shutdown: None, .. },
        ] if headers.windows(2).any(|headers| headers == [
            ("X-Order".to_string(), "first".to_string()),
            ("X-Order".to_string(), "second".to_string()),
        ]) && bytes == b"before" && report.finalized_early && !report.aborted
    ));

    let control = Arc::new(ExecutionControl::default());
    control.mark_client_closed();
    let frames = execute_response_probe(
        &controlled,
        ExecutionOptions::default().control(control),
        None,
    )?;
    assert!(matches!(
        &frames[..],
        [
            WorkerResponseFrame::ResponseAbort {
                reason: WorkerAbortReason::ClientClosed,
                ..
            },
            WorkerResponseFrame::RequestDone { report, .. },
        ] if report.client_closed && !report.aborted && report.abort_reason.is_none()
    ));

    let frames = execute_response_probe(&limited, ExecutionOptions::default(), Some(4))?;
    assert!(matches!(
        &frames[..],
        [
            WorkerResponseFrame::ResponseAbort {
                reason: WorkerAbortReason::SinkFailure,
                ..
            },
            WorkerResponseFrame::RequestDone { report, .. },
        ] if report.aborted
            && !report.client_closed
            && report.abort_reason == Some(WorkerAbortReason::SinkFailure)
    ));

    Ok(())
}

fn verify_dynamic_shutdown_relay_bridge() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempdir()?;
    let early = temp.path().join("relay-early.php");
    std::fs::write(
        &early,
        "<?php echo 'before'; fastcgi_finish_request(); echo 'late';",
    )?;
    let identity = WorkerIdentity::new(
        0,
        std::num::NonZeroU64::MIN,
        NonZeroU32::new(std::process::id()).ok_or("zero PID")?,
    );
    let writer = SharedBuffer::default();
    let samples = Arc::new(AtomicUsize::new(0));
    let source_samples = Arc::clone(&samples);
    let mut session = WorkerResponseSession::new(writer.clone(), 10, identity)
        .with_shutdown_relay_source(move || {
            let sample = source_samples.fetch_add(1, Ordering::SeqCst) + 1;

            Ok(Some(shutdown_relay(format!("sample-{sample}"))))
        })?;
    let sink = session.take_sink()?;
    let report = Engine::execute_with_sink(ripht_php_sapi::ExecutionContext::script(&early), sink)?;
    let completed = completed_request(10, identity)?;
    session.complete(report, completed)?;

    let frames = writer.frames()?;
    assert_eq!(samples.load(Ordering::SeqCst), 3);
    assert!(matches!(
        &frames[..],
        [
            WorkerResponseFrame::Head {
                shutdown: Some(head),
                ..
            },
            WorkerResponseFrame::Body { bytes, .. },
            WorkerResponseFrame::ResponseEnd {
                shutdown: Some(end),
                ..
            },
            WorkerResponseFrame::RequestDone {
                shutdown: Some(done),
                report,
                ..
            },
        ] if head.reason.as_deref() == Some("sample-1")
            && head.source.as_deref() == Some("source-sample-1")
            && end.reason.as_deref() == Some("sample-2")
            && end.source.as_deref() == Some("source-sample-2")
            && done.reason.as_deref() == Some("sample-3")
            && done.source.as_deref() == Some("source-sample-3")
            && bytes == b"before"
            && report.finalized_early
    ));

    let writer = SharedBuffer::default();
    let samples = Arc::new(AtomicUsize::new(0));
    let source_samples = Arc::clone(&samples);
    let mut session = WorkerResponseSession::new(writer.clone(), 11, identity)
        .with_shutdown_relay_source(move || {
            let sample = source_samples.fetch_add(1, Ordering::SeqCst) + 1;
            if sample == 3 {
                Err(io::Error::other("injected terminal relay failure"))
            } else {
                Ok(Some(shutdown_relay(format!("sample-{sample}"))))
            }
        })?;
    let sink = session.take_sink()?;
    let report = Engine::execute_with_sink(ripht_php_sapi::ExecutionContext::script(&early), sink)?;
    let completed = completed_request(11, identity)?;
    let error = session.complete(report, completed).unwrap_err();

    assert!(matches!(
        error,
        WorkerResponseError::ShutdownRelaySource(error)
            if error.to_string() == "injected terminal relay failure"
    ));
    assert_eq!(samples.load(Ordering::SeqCst), 3);
    assert!(matches!(
        &writer.frames()?[..],
        [
            WorkerResponseFrame::Head { .. },
            WorkerResponseFrame::Body { bytes, .. },
            WorkerResponseFrame::ResponseEnd { .. },
        ] if bytes == b"before"
    ));

    Ok(())
}

fn shutdown_relay(reason: String) -> ShutdownRelay {
    let source = format!("source-{reason}");
    ShutdownRelay {
        reason: Some(reason),
        source: Some(source),
        graceful_remaining_ns: Some(1_000),
        hard_remaining_ns: Some(2_000),
        cancel: false,
        force: false,
    }
}

fn verify_pre_execution_completion() -> Result<(), Box<dyn std::error::Error>> {
    let identity = WorkerIdentity::new(
        0,
        std::num::NonZeroU64::MIN,
        NonZeroU32::new(std::process::id()).ok_or("zero PID")?,
    );
    let writer = SharedBuffer::default();
    let samples = Arc::new(AtomicUsize::new(0));
    let source_samples = Arc::clone(&samples);
    let mut session = WorkerResponseSession::new(writer.clone(), 12, identity)
        .with_shutdown_relay_source(move || {
            let sample = source_samples.fetch_add(1, Ordering::SeqCst) + 1;

            Ok(Some(shutdown_relay(format!("pre-execution-{sample}"))))
        })?;
    let mut sink = session.take_sink()?;

    assert_eq!(
        sink.send_headers(400, &[ResponseHeader::new("content-type", "text/plain")]),
        SinkResult::Continue
    );
    assert_eq!(sink.write(b"bad request\n"), SinkResult::Continue);
    assert_eq!(sink.finish(), SinkResult::Continue);
    let completed = completed_request(12, identity)?;
    let report = session.complete_without_execution(error_report(400), completed)?;

    assert_eq!(report.status_code, 400);
    assert!(!report.php_success);
    assert_eq!(samples.load(Ordering::SeqCst), 3);
    assert!(matches!(
        &writer.frames()?[..],
        [
            WorkerResponseFrame::Head {
                status: 400,
                shutdown: Some(head),
                ..
            },
            WorkerResponseFrame::Body { bytes, .. },
            WorkerResponseFrame::ResponseEnd {
                shutdown: Some(end),
                ..
            },
            WorkerResponseFrame::RequestDone {
                report,
                shutdown: Some(done),
                ..
            },
        ] if bytes == b"bad request\n"
            && head.reason.as_deref() == Some("pre-execution-1")
            && end.reason.as_deref() == Some("pre-execution-2")
            && done.reason.as_deref() == Some("pre-execution-3")
            && report.status_code == 400
            && !report.php_success
    ));

    let writer = SharedBuffer::default();
    let mut session = WorkerResponseSession::new(writer, 13, identity);
    let _sink = session.take_sink()?;
    let completed = completed_request(13, identity)?;
    assert!(matches!(
        session.complete_without_execution(error_report(500), completed),
        Err(WorkerResponseError::ResponseOpen)
    ));

    let writer = SharedBuffer::default();
    let mut session = WorkerResponseSession::new(writer, 14, identity);
    let mut sink = session.take_sink()?;
    assert_eq!(sink.finish(), SinkResult::Continue);
    let completed = completed_request(15, identity)?;
    assert!(matches!(
        session.complete_without_execution(error_report(500), completed),
        Err(WorkerResponseError::CompletionIdentity)
    ));

    let writer = SharedBuffer::default();
    let samples = Arc::new(AtomicUsize::new(0));
    let source_samples = Arc::clone(&samples);
    let mut session = WorkerResponseSession::new(writer.clone(), 16, identity)
        .with_shutdown_relay_source(move || {
            let sample = source_samples.fetch_add(1, Ordering::SeqCst) + 1;
            if sample == 3 {
                Err(io::Error::other("injected pre-execution relay failure"))
            } else {
                Ok(None)
            }
        })?;
    let mut sink = session.take_sink()?;
    assert_eq!(sink.finish(), SinkResult::Continue);
    let completed = completed_request(16, identity)?;
    let error = session
        .complete_without_execution(error_report(500), completed)
        .unwrap_err();
    assert!(matches!(
        error,
        WorkerResponseError::ShutdownRelaySource(error)
            if error.to_string() == "injected pre-execution relay failure"
    ));
    assert_eq!(samples.load(Ordering::SeqCst), 3);
    assert!(matches!(
        &writer.frames()?[..],
        [
            WorkerResponseFrame::Head { .. },
            WorkerResponseFrame::ResponseEnd { .. },
        ]
    ));

    let writer = SharedBuffer::default();
    let samples = Arc::new(AtomicUsize::new(0));
    let source_samples = Arc::clone(&samples);
    let mut session = WorkerResponseSession::new(writer.clone(), 17, identity)
        .with_shutdown_relay_source(move || {
            let sample = source_samples.fetch_add(1, Ordering::SeqCst) + 1;
            if sample == 2 {
                Err(io::Error::other("injected sink relay failure"))
            } else {
                Ok(None)
            }
        })?;
    let mut sink = session.take_sink()?;
    assert_eq!(sink.write(b"failed"), SinkResult::Continue);
    assert_eq!(sink.finish(), SinkResult::Abort);
    let completed = completed_request(17, identity)?;
    let error = session
        .complete_without_execution(error_report(500), completed)
        .unwrap_err();
    assert!(matches!(
        error,
        WorkerResponseError::ShutdownRelaySource(error)
            if error.to_string() == "injected sink relay failure"
    ));
    assert_eq!(samples.load(Ordering::SeqCst), 2);
    assert!(matches!(
        &writer.frames()?[..],
        [
            WorkerResponseFrame::Head { .. },
            WorkerResponseFrame::Body { bytes, .. },
        ] if bytes == b"failed"
    ));

    Ok(())
}

fn error_report(status: u16) -> WorkerExecutionReport {
    WorkerExecutionReport {
        status_code: status,
        exit_status: 1,
        php_success: false,
        finalized_early: false,
        aborted: false,
        client_closed: false,
        timed_out: false,
        post_finish_duration_ns: None,
        abort_reason: None,
        messages: Vec::new(),
    }
}

fn execute_response_probe(
    script: &std::path::Path,
    options: ExecutionOptions,
    buffer_limit: Option<usize>,
) -> Result<Vec<WorkerResponseFrame>, Box<dyn std::error::Error>> {
    let identity = WorkerIdentity::new(
        0,
        std::num::NonZeroU64::MIN,
        NonZeroU32::new(std::process::id()).ok_or("zero PID")?,
    );
    let writer = SharedBuffer::default();
    let mut session = buffer_limit.map_or_else(
        || WorkerResponseSession::new(writer.clone(), 9, identity),
        |limit| WorkerResponseSession::with_buffer_limit(writer.clone(), 9, identity, limit),
    );
    let sink = session.take_sink()?;
    let report = Engine::execute_with_sink_and_options(
        ripht_php_sapi::ExecutionContext::script(script),
        sink,
        options,
    )?;
    let completed = completed_request(9, identity)?;
    session.complete(report, completed)?;

    writer.frames()
}

fn completed_request(
    request_id: u64,
    identity: WorkerIdentity,
) -> Result<ripht_php_worker::CompletedRequest, Box<dyn std::error::Error>> {
    let (reader, mut writer) = UnixStream::pair()?;
    let input = WorkerInput::<()>::spawn(reader, identity)?;
    write_frame(
        &mut writer,
        &WorkerInputFrame::request(request_id, identity, None, ()),
    )?;
    let request = input.next_request()?.ok_or("missing completion request")?;
    let completed = input.complete(request.request_id(), request.identity())?;
    drop(writer);
    assert!(input.next_request()?.is_none());
    input.join()?;

    Ok(completed)
}

#[derive(Clone, Default)]
struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

impl SharedBuffer {
    fn frames(&self) -> Result<Vec<WorkerResponseFrame>, Box<dyn std::error::Error>> {
        let bytes = self.0.lock().map_err(|_| "buffer lock poisoned")?.clone();
        let mut bytes = bytes.as_slice();
        let mut frames = Vec::new();

        while let Some(frame) = read_frame(&mut bytes)? {
            frames.push(frame);
        }

        Ok(frames)
    }
}

impl Write for SharedBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .map_err(|_| std::io::Error::other("buffer lock poisoned"))?
            .extend_from_slice(bytes);

        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct FinishSignalSink {
    finished: bool,
    finished_tx: Option<mpsc::SyncSender<()>>,
}

impl FinishSignalSink {
    fn new(finished_tx: mpsc::SyncSender<()>) -> Self {
        Self {
            finished: false,
            finished_tx: Some(finished_tx),
        }
    }
}

impl ResponseSink for FinishSignalSink {
    fn send_headers(&mut self, _status: u16, _headers: &[ResponseHeader]) -> SinkResult {
        SinkResult::Continue
    }

    fn write(&mut self, _bytes: &[u8]) -> SinkResult {
        SinkResult::Continue
    }

    fn flush(&mut self) -> SinkResult {
        SinkResult::Continue
    }

    fn finish(&mut self) -> SinkResult {
        self.finished = true;

        if let Some(finished) = self.finished_tx.take() {
            let _ = finished.send(());
        }

        SinkResult::Continue
    }

    fn abort(&mut self, _reason: AbortReason) {
        self.finished = true;
    }

    fn is_finished(&self) -> bool {
        self.finished
    }
}

fn verify_bidirectional_execution_control() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempdir()?;
    let probe = temp.path().join("control.php");
    let post_finish = temp.path().join("post-finish.php");
    std::fs::write(
        &probe,
        r#"<?php for ($i = 0; $i < 500; $i++) { echo "x"; usleep(1000); }"#,
    )?;
    std::fs::write(
        &post_finish,
        r#"<?php echo "response"; fastcgi_finish_request(); usleep(100000);"#,
    )?;

    let immediate = execute_control_probe(
        1,
        probe.clone(),
        None,
        true,
        |writer, request_id, identity, _finished| {
            write_frame(
                writer,
                &WorkerInputFrame::<PathBuf>::control(
                    request_id,
                    identity,
                    WorkerControlAction::ClientClosed,
                ),
            )?;

            Ok(None)
        },
    )?;
    assert!(immediate.client_closed);
    assert!(!immediate.timed_out);
    assert_eq!(immediate.abort_reason, None);

    let during = execute_control_probe(
        2,
        probe.clone(),
        None,
        false,
        |writer, request_id, identity, _finished| {
            let mut writer = writer.try_clone()?;

            Ok(Some(std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(10));
                write_frame(
                    &mut writer,
                    &WorkerInputFrame::<PathBuf>::control(
                        request_id,
                        identity,
                        WorkerControlAction::HostAbort,
                    ),
                )
                .expect("host-abort control");
            })))
        },
    )?;
    assert!(during.aborted);
    assert!(!during.client_closed);
    assert_eq!(during.abort_reason, Some(AbortReason::HostAbort));

    let deadline = execute_control_probe(
        3,
        probe,
        Some(Duration::ZERO),
        false,
        |_writer, _request_id, _identity, _finished| Ok(None),
    )?;
    assert!(deadline.aborted);
    assert!(deadline.timed_out);
    assert_eq!(deadline.abort_reason, Some(AbortReason::DeadlineExceeded));

    let post_response = execute_control_probe(
        4,
        post_finish,
        None,
        false,
        |writer, request_id, identity, finished| {
            let mut writer = writer.try_clone()?;

            Ok(Some(std::thread::spawn(move || {
                finished
                    .expect("finish receiver")
                    .recv()
                    .expect("response finish");
                write_frame(
                    &mut writer,
                    &WorkerInputFrame::<PathBuf>::control(
                        request_id,
                        identity,
                        WorkerControlAction::ClientClosed,
                    ),
                )
                .expect("post-response control");
            })))
        },
    )?;
    assert!(post_response.finalized_early);
    assert!(post_response.client_closed);
    assert!(post_response.post_finish_duration.is_some());

    Ok(())
}

fn execute_control_probe<F>(
    request_id: u64,
    script: PathBuf,
    deadline_remaining: Option<Duration>,
    wait_for_client_closed: bool,
    start_control: F,
) -> Result<ExecutionReport, Box<dyn std::error::Error>>
where
    F: FnOnce(
        &mut UnixStream,
        u64,
        WorkerIdentity,
        Option<mpsc::Receiver<()>>,
    ) -> Result<Option<std::thread::JoinHandle<()>>, Box<dyn std::error::Error>>,
{
    let identity = WorkerIdentity::new(
        0,
        std::num::NonZeroU64::MIN,
        NonZeroU32::new(std::process::id()).ok_or("zero PID")?,
    );
    let (reader, mut writer) = UnixStream::pair()?;
    let input = WorkerInput::<PathBuf>::spawn(reader, identity)?;
    write_frame(
        &mut writer,
        &WorkerInputFrame::request(request_id, identity, deadline_remaining, script),
    )?;
    let request = input.next_request()?.ok_or("missing control request")?;
    let (finish_tx, finish_rx) = mpsc::sync_channel(1);
    let control = start_control(&mut writer, request_id, identity, Some(finish_rx))?;

    if wait_for_client_closed {
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while !request.control().is_client_closed() {
            if std::time::Instant::now() >= deadline {
                return Err("immediate control was not applied".into());
            }

            std::thread::yield_now();
        }
    }

    let (script, options) = request.into_payload_and_options();
    let sink = FinishSignalSink::new(finish_tx);
    let report = Engine::execute_with_sink_and_options(
        ripht_php_sapi::ExecutionContext::script(script),
        sink,
        options,
    )?;

    if let Some(control) = control {
        control.join().map_err(|_| "control sender panicked")?;
    }

    input.complete(request_id, identity)?;
    drop(writer);
    assert!(input.next_request()?.is_none());
    input.join()?;

    Ok(report)
}

fn worker() -> Result<(), Box<dyn std::error::Error>> {
    Engine::configure(
        SapiConfig::new()
            .sapi_name("embed")
            .function_tracing(ripht_php_worker::trace_observer_requested()),
    )?;
    // The same loop the engine ships, so this exercises what production runs
    // rather than a second implementation that happens to agree with it.
    PhpWorker::new(|_init: TestInit| {
        Engine::start().expect("engine failed to start");
        Ok::<_, WorkerRuntimeIdentityError>(WorkerEngine::new(WorkerRuntimeIdentity::try_new(
            "fixture:request-map",
            "fixture",
            Vec::new(),
        )?))
    })
    .serve()?;

    Ok(())
}

async fn real_php_request_mapping() -> Result<(), Box<dyn std::error::Error>> {
    let temp = tempdir()?;
    let public = temp.path().join("public");
    std::fs::create_dir(&public)?;
    std::fs::write(
        public.join("index.php"),
        r#"<?php
header('Content-Type: application/json');
echo json_encode([
    'pid' => getmypid(),
    'server' => [
        'host' => $_SERVER['HTTP_HOST'] ?? null,
        'name' => $_SERVER['SERVER_NAME'] ?? null,
        'port' => $_SERVER['SERVER_PORT'] ?? null,
        'feature' => $_SERVER['HTTP_X_FEATURE'] ?? null,
        'cookie' => $_SERVER['HTTP_COOKIE'] ?? null,
        'content_type' => $_SERVER['CONTENT_TYPE'] ?? null,
        'content_length' => $_SERVER['CONTENT_LENGTH'] ?? null,
        'te' => $_SERVER['HTTP_TE'] ?? null,
    ],
    'cookies' => $_COOKIE,
]);
"#,
    )?;

    let resolver = ServeResolver::new(temp.path(), &ResolverConfig::default())?;
    let command = WorkerCommand::new(std::env::current_exe()?)?.arg("--worker");
    let pool = PoolConfig::builder(WorkerCount::Fixed(
        NonZeroU32::new(1).ok_or("worker count")?,
    ))
    .queue(NonZeroU32::new(1).ok_or("queue capacity")?)
    .max_requests(NonZeroU32::new(100).ok_or("request limit")?)
    .request_timeout(Duration::from_secs(3))
    .startup_timeout(Duration::from_secs(1))
    .shutdown_grace(Duration::from_millis(50))
    .restart(RestartPolicy::OnCrash)
    .build()?;
    let runtime = Arc::new(
        HostRuntime::start(
            pool,
            vec![command],
            TestInit {
                application: "request-map".to_string(),
            },
            resolver,
        )
        .await?,
    );
    let router = host_router(
        Arc::clone(&runtime),
        || PhpAdapter {
            status: None,
            body: Vec::new(),
        },
        HostRouterConfig::new(NonZeroUsize::new(1024).ok_or("body limit")?),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let (shutdown, signal) = oneshot::channel();
    let server = tokio::spawn(serve_router(listener, router, async move {
        let _ = signal.await;
    }));

    let response = request(
        address,
        "POST http://target.test:8443/users?active=1 HTTP/1.1\r\nHost: stale.test:8080\r\nX-Feature: first\r\nX-Feature: second\r\nCookie: first=1\r\nCookie: second=2\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await?;
    assert_eq!(response.status, 200);
    let mapped: Value = serde_json::from_slice(&response.body)?;
    assert_eq!(mapped["server"]["host"], "target.test:8443");
    assert_eq!(mapped["server"]["name"], "target.test");
    assert_eq!(mapped["server"]["port"], address.port().to_string());
    assert_eq!(mapped["server"]["feature"], "first, second");
    assert_eq!(mapped["server"]["cookie"], "first=1; second=2");
    assert_eq!(mapped["server"]["content_type"], "application/json");
    assert_eq!(mapped["server"]["content_length"], "2");
    assert_eq!(mapped["cookies"]["first"], "1");
    assert_eq!(mapped["cookies"]["second"], "2");
    let worker_pid = mapped["pid"].clone();

    let rapid_request = "GET / HTTP/1.1\r\nHost: target.test\r\nConnection: close\r\n\r\n";
    let (first, second) = tokio::join!(
        request(address, rapid_request),
        request(address, rapid_request),
    );
    for response in [first?, second?] {
        assert_eq!(response.status, 200);
        let mapped: Value = serde_json::from_slice(&response.body)?;
        assert_eq!(mapped["pid"], worker_pid);
    }

    let response = request(
        address,
        "GET / HTTP/1.1\r\nHost: target.test\r\nX-Foo: first\r\nX_Foo: second\r\nConnection: close\r\n\r\n",
    )
    .await?;
    assert_eq!(
        response.status,
        400,
        "{}",
        String::from_utf8_lossy(&response.body)
    );

    let response = request(
        address,
        "POST / HTTP/1.1\r\nHost: target.test\r\nContent-Type: application/json\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await?;
    assert_eq!(response.status, 200);
    let mapped: Value = serde_json::from_slice(&response.body)?;
    assert_eq!(mapped["pid"], worker_pid);
    assert_eq!(mapped["server"]["content_length"], "0");

    let response = request(
        address,
        "POST / HTTP/1.1\r\nHost: target.test\r\nContent-Type: not a media type\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await?;
    assert_eq!(response.status, 400);

    shutdown.send(()).map_err(|_| "server already stopped")?;
    server.await??;
    runtime
        .shutdown(ShutdownRequest::forced(Some("test".to_string())))
        .await?;

    verify_modern_php_projection(&public)?;

    Ok(())
}

/// Requests PHP files over HTTP by each name that leads to one, in every mode.
async fn php_files_run_by_every_name() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::symlink;

    let temp = tempdir()?;
    let public = temp.path().join("public");
    let script = "<?php echo 'ran ', $_SERVER['SCRIPT_NAME'];";
    std::fs::create_dir_all(public.join("foo"))?;
    for name in ["index.php", "legacy.PHP", "foo/bar.php", "x.inc"] {
        std::fs::write(public.join(name), script)?;
    }
    std::fs::write(public.join("site.css"), "body{}")?;
    symlink("index.php", public.join("page.txt"))?;
    symlink("index.php", public.join("site.css.gz"))?;
    symlink("x.inc", public.join("x.php"))?;
    std::fs::write(temp.path().join("router.php"), "<?php return false;")?;

    for (mode, symlinks, router) in [
        (ServeMode::FrontController, SymlinkPolicy::DenyEscape, None),
        (ServeMode::ScriptFile, SymlinkPolicy::DenyEscape, None),
        (
            ServeMode::DevelopmentServer,
            SymlinkPolicy::DenyEscape,
            None,
        ),
        (
            ServeMode::DevelopmentServer,
            SymlinkPolicy::DenyEscape,
            Some(PathBuf::from("router.php")),
        ),
        (ServeMode::DevelopmentServer, SymlinkPolicy::Allow, None),
    ] {
        let case = format!("{mode:?} {symlinks:?} {router:?}");
        let mut config = ResolverConfig::default();
        config.mode = mode;
        config.symlinks = symlinks;
        config.router = router;
        let one = NonZeroU32::MIN;
        let server = ServerBuilder::new(
            "127.0.0.1:0".parse()?,
            PoolConfig::builder(WorkerCount::Fixed(one)).build()?,
            vec![WorkerCommand::new(std::env::current_exe()?)?.arg("--worker")],
            TestInit {
                application: "php-files".to_string(),
            },
            ServeResolver::new(temp.path(), &config)?,
            || PhpAdapter {
                status: None,
                body: Vec::new(),
            },
            HostRouterConfig::new(NonZeroUsize::new(1024).ok_or("body limit")?),
        )
        .start()
        .await?;
        let address = server.local_address();

        for uri in ["/legacy.PHP", "/page.txt", "/foo/bar.php"] {
            let response = get(address, uri, "").await?;
            assert_eq!(response.status, 200, "{case} {uri}");
            assert_eq!(
                String::from_utf8(response.body)?,
                format!("ran {uri}"),
                "{case}"
            );
        }

        let response = get(address, "/x.php", "").await?;
        let runs = symlinks == SymlinkPolicy::Allow;
        assert_eq!(response.status, if runs { 200 } else { 403 }, "{case}");

        for uri in [
            "/index.php",
            "/index.PHP",
            "/%69ndex.%50HP",
            "/index.PHP/",
            "/legacy.PHP",
            "/legacy.PHP/x",
            "/foo/bar.PHP/x",
            "/foo//bar.PHP",
            "/page.txt",
            "/x.php",
            "/x.php/info",
            "/site.css",
        ] {
            for headers in [
                "",
                "Range: bytes=0-4\r\n",
                "If-None-Match: \"other\"\r\n",
                "Accept-Encoding: gzip\r\n",
            ] {
                let body = get(address, uri, headers).await?.body;
                assert!(
                    !String::from_utf8_lossy(&body).contains("<?php"),
                    "{case} {uri} {headers:?}"
                );
            }
        }

        server
            .shutdown(ShutdownRequest::forced(Some("test".to_string())))
            .await?;
    }

    Ok(())
}

async fn get(
    address: std::net::SocketAddr,
    uri: &str,
    headers: &str,
) -> Result<HttpResponse, Box<dyn std::error::Error>> {
    request(
        address,
        &format!("GET {uri} HTTP/1.1\r\nHost: target.test\r\n{headers}Connection: close\r\n\r\n"),
    )
    .await
}

fn verify_modern_php_projection(
    public: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let script = public.join("index.php");
    for (protocol, authority, scheme, tls, headers) in [
        (
            "HTTP/2.0",
            Some("h2.test:8443"),
            "http",
            false,
            vec![("te", b"trailers".as_slice())],
        ),
        (
            "HTTP/3.0",
            None,
            "https",
            true,
            vec![
                ("host", b"h3.test:9443".as_slice()),
                ("te", b"Trailers, trailers".as_slice()),
            ],
        ),
    ] {
        let frame: PhpRequestFrame = serde_json::from_value(json!({
            "version": ripht_php_worker::PHP_REQUEST_FRAME_VERSION,
            "method": "GET",
            "protocol": protocol,
            "request_uri": "/",
            "query_string": "",
            "headers": headers,
            "body": [],
            "script_filename": script,
            "script_name": "/index.php",
            "path_info": "",
            "document_root": public,
            "authority": authority,
            "target_scheme": scheme,
            "connection": {
                "remote_addr": "127.0.0.1:49152",
                "local_addr": "127.0.0.1:9000",
                "tls": tls
            }
        }))?;
        let expected_host = authority.unwrap_or("h3.test:9443");
        let result = Engine::execute(execution_context(&frame)?)?;
        let mapped: Value = serde_json::from_slice(result.body())?;
        assert_eq!(mapped["server"]["host"], expected_host);
        assert_eq!(mapped["server"]["te"], Value::Null);
    }

    Ok(())
}

struct HttpResponse {
    status: u16,
    body: Vec<u8>,
}

async fn request(
    address: std::net::SocketAddr,
    request: &str,
) -> Result<HttpResponse, Box<dyn std::error::Error>> {
    let mut stream = tokio::net::TcpStream::connect(address).await?;
    stream.write_all(request.as_bytes()).await?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await?;
    let boundary = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or("response header boundary")?;
    let head = std::str::from_utf8(&response[..boundary])?;
    let status = head
        .split_ascii_whitespace()
        .nth(1)
        .ok_or("response status")?
        .parse()?;

    Ok(HttpResponse {
        status,
        body: response[boundary + 4..].to_vec(),
    })
}
