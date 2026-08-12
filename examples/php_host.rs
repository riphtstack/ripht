//! A PHP application served end to end: real files on disk in, HTTP out.
//!
//! Serves `examples/fixtures`, an application in the CodeIgniter shape. Its
//! front controller does *auto-routing* — the URL picks a controller file, the
//! next segment names a method on the class that file declares, and the rest
//! become that method's arguments. The controllers are plain classes holding
//! no dispatch code, and they live outside the public root, so none of them is
//! reachable as a file. Beside them sits one classic single-file endpoint, the
//! older shape the same host still serves.
//!
//! Static files never reach PHP; the host answers them in-process, before
//! reserving a worker.
//!
//! Run: `cargo run --example php_host`
//!      `cargo run --example php_host -- --mode script-file`
//!
//! ```text
//! request                     front-controller            script-file
//! /about.html                 static, text/html           static, text/html
//! /status.json                static, json                static, json
//! /                           Home::index()               Home::index()
//! /about                      Home::about()               404
//! /api/v1/foo/getUsers        Api\V1\Foo::getUsers()      404
//! /api/v1/foo.php/getUsers    the same, extension ignored 404
//! /api/v1/foo/getUser/2       Api\V1\Foo::getUser('2')    404
//! /api/v1/ping.php            the single-file endpoint    the same
//! /api/v1/ping.php/xyz        router 404                  ping.php, PATH_INFO=/xyz
//! ```
//!
//! The two modes ask different questions. Front-controller mode sends anything
//! it cannot find on disk to one script and leaves `PATH_INFO` empty, so the
//! application owns routing — which is how the auto-routing column works at
//! all. Script-file mode resolves a `.php` file from the path itself and hands
//! the remainder over as `PATH_INFO`, which suits one-file-per-endpoint code
//! and cannot reach a controller that is not a file under the public root.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ripht_host::{
    DynamicRequest, HostRouterConfig, HostRuntime, PhpRequestPayload, PhpResponseEvent, PoolConfig,
    ResolverConfig, RestartPolicy, RuntimeAdapter, RuntimeError, ServeMode, ServeResolver,
    ShutdownRequest, WorkerCommand, WorkerCount, host_router, project_request, serve_router,
};
use serde::{Deserialize, Serialize};

mod private_php_worker {
    use std::io::Write;
    use std::num::NonZeroU32;
    use std::sync::{Arc, Mutex};

    use super::DemoInit;
    use ripht_php_sapi::RiphtSapi;
    use ripht_php_worker::{
        PROTOCOL_VERSION, PhpRequestFrame, WorkerIdentity, WorkerInit, WorkerInput, WorkerReady,
        WorkerResponseSession, WorkerRuntimeIdentity, execution_context, read_frame, write_frame,
    };

    pub(super) fn run() -> Result<(), Box<dyn std::error::Error>> {
        let mut input = std::io::stdin();
        let init: WorkerInit<DemoInit> = read_frame(&mut input)?.ok_or("missing worker init")?;
        let pid = NonZeroU32::new(std::process::id()).ok_or("zero PID")?;
        let identity = WorkerIdentity::new(init.slot_id, init.generation, pid);
        let output = SharedOutput::default();
        write_frame(
            &mut output.clone(),
            &WorkerReady {
                protocol: PROTOCOL_VERSION,
                identity,
                runtime: WorkerRuntimeIdentity::try_new("fixture:php-host", "fixture", Vec::new())?,
            },
        )?;
        let input = WorkerInput::<PhpRequestFrame>::spawn(input, identity)?;
        let php = RiphtSapi::instance();

        while let Some(request) = input.next_request()? {
            let request_id = request.request_id();
            let request_identity = request.identity();
            let (payload, options) = request.into_payload_and_options();
            let context = execution_context(&payload)?;
            let mut session =
                WorkerResponseSession::new(output.clone(), request_id, request_identity);
            let sink = session.take_sink()?;
            let report = php.execute_with_sink_and_options(context, sink, options)?;
            let completed = input.complete(request_id, request_identity)?;
            session.complete(report, completed)?;
        }
        input.join()?;

        Ok(())
    }

    #[derive(Clone)]
    struct SharedOutput(Arc<Mutex<std::io::Stdout>>);

    impl Default for SharedOutput {
        fn default() -> Self {
            Self(Arc::new(Mutex::new(std::io::stdout())))
        }
    }

    impl Write for SharedOutput {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .map_err(|_| std::io::Error::other("worker output lock poisoned"))?
                .write(bytes)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.0
                .lock()
                .map_err(|_| std::io::Error::other("worker output lock poisoned"))?
                .flush()
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct DemoInit {
    application: String,
}

struct PhpAdapter {
    report_file: Option<ReportFile>,
}

impl RuntimeAdapter<DynamicRequest> for PhpAdapter {
    type Payload = PhpRequestPayload;
    type Response = ();

    fn project(&mut self, request: DynamicRequest) -> Result<Self::Payload, RuntimeError> {
        project_request(request).map_err(Into::into)
    }

    fn emit(&mut self, frame: &PhpResponseEvent) -> Result<(), RuntimeError> {
        if let (Some(report_file), PhpResponseEvent::RequestDone { .. }) =
            (&self.report_file, frame)
        {
            report_file.append(frame)?;
        }

        Ok(())
    }

    fn finish(self) -> Result<Self::Response, RuntimeError> {
        Ok(())
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().nth(1).as_deref() == Some("--worker") {
        return private_php_worker::run();
    }

    let mut address = "127.0.0.1:9088".to_string();
    let mut report_file = None;
    let mut root = PathBuf::from(DEFAULT_ROOT);
    let mut mode = ServeMode::FrontController;
    let mut args = std::env::args().skip(1);
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--addr" => address = value(&mut args, "--addr")?,
            "--root" => root = PathBuf::from(value(&mut args, "--root")?),
            "--mode" => {
                mode = match value(&mut args, "--mode")?.as_str() {
                    "front-controller" => ServeMode::FrontController,
                    "script-file" => ServeMode::ScriptFile,
                    other => {
                        return Err(format!(
                            "--mode expects front-controller or script-file, got {other}"
                        )
                        .into());
                    }
                }
            }
            "--report-file" => {
                report_file = Some(PathBuf::from(value(&mut args, "--report-file")?));
            }
            _ => return Err(format!("unknown argument: {argument}").into()),
        }
    }
    let report_file = report_file.map(ReportFile::open).transpose()?;

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve(address, root, mode, report_file))
}

/// The fixture application, resolved against this crate rather than the
/// working directory, so the example runs from anywhere.
const DEFAULT_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/fixtures");

/// Takes a flag's value, refusing to accept the next flag as one.
///
/// `--root --report-file out.jsonl` previously consumed `--report-file` as the
/// document root and then served a directory that does not exist.
fn value(
    args: &mut impl Iterator<Item = String>,
    flag: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    match args.next() {
        Some(value) if !value.starts_with("--") => Ok(value),
        Some(value) => Err(format!("{flag} requires a value, found the flag {value}").into()),
        None => Err(format!("{flag} requires a value").into()),
    }
}

async fn serve(
    address: String,
    root: PathBuf,
    mode: ServeMode,
    report_file: Option<ReportFile>,
) -> Result<(), Box<dyn std::error::Error>> {
    let resolver = ServeResolver::new(
        &root,
        &ResolverConfig {
            mode,
            ..ResolverConfig::default()
        },
    )?;
    let command = WorkerCommand::new(std::env::current_exe()?)?.arg("--worker");
    let config = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .queue(NonZeroU32::new(128).ok_or("queue capacity")?)
        .max_requests(NonZeroU32::new(1_000_000).ok_or("request limit")?)
        .request_timeout(Duration::from_secs(30))
        .startup_timeout(Duration::from_secs(5))
        .shutdown_grace(Duration::from_millis(100))
        .restart(RestartPolicy::OnCrash)
        .build()?;
    let runtime = Arc::new(
        HostRuntime::start(
            config,
            vec![command],
            DemoInit {
                application: "php-host".to_string(),
            },
            resolver,
        )
        .await?,
    );
    let router = host_router(
        Arc::clone(&runtime),
        move || PhpAdapter {
            report_file: report_file.clone(),
        },
        HostRouterConfig::new(NonZeroUsize::new(128 * 1024 * 1024).ok_or("body limit")?),
    );
    let listener = tokio::net::TcpListener::bind(&address).await?;
    let mode = match mode {
        ServeMode::FrontController => "front-controller",
        ServeMode::ScriptFile => "script-file",
    };
    eprintln!(
        "php-host listening on http://{} serving {} in {mode} mode",
        listener.local_addr()?,
        root.display(),
    );

    let shutdown = async {
        #[cfg(unix)]
        {
            let mut terminate =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("install SIGTERM handler");
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {},
                _ = terminate.recv() => {},
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    };
    let serve_result = serve_router(listener, router, shutdown).await;
    let shutdown_result = runtime
        .shutdown(ShutdownRequest::graceful(
            Some("server signal".to_string()),
            Some(Duration::from_millis(100)),
            Some(Duration::from_secs(2)),
        )?)
        .await;
    serve_result?;
    shutdown_result?;
    Ok(())
}

#[derive(Clone)]
struct ReportFile(Arc<Mutex<File>>);

impl ReportFile {
    fn open(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;

        Ok(Self(Arc::new(Mutex::new(file))))
    }

    fn append(&self, event: &PhpResponseEvent) -> Result<(), RuntimeError> {
        let mut file = self
            .0
            .lock()
            .map_err(|_| RuntimeError::Io(std::io::Error::other("report file lock poisoned")))?;

        serde_json::to_writer(&mut *file, event)
            .map_err(|error| RuntimeError::Io(std::io::Error::other(error)))?;
        file.write_all(b"\n")?;
        file.flush()?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ripht_host::{PhpExecutionReport, PhpResponseEvent, RuntimeAdapter};
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn report_file_contains_only_request_done_frames() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempdir()?;
        let path = temp.path().join("request-done.jsonl");
        let mut adapter = PhpAdapter {
            report_file: Some(ReportFile::open(&path)?),
        };
        adapter.emit(&PhpResponseEvent::Body {
            bytes: b"before".to_vec(),
        })?;
        let report = PhpExecutionReport {
            status_code: 204,
            exit_status: 0,
            php_success: true,
            finalized_early: false,
            aborted: false,
            client_closed: false,
            timed_out: false,
            post_finish_duration_ns: None,
            abort_reason: None,
            messages: Vec::new(),
        };
        adapter.emit(&PhpResponseEvent::RequestDone {
            report,
            shutdown: None,
        })?;

        let contents = std::fs::read_to_string(path)?;
        let lines = contents.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), 1);

        let frame = serde_json::from_str::<PhpResponseEvent>(lines[0])?;
        assert!(matches!(
            frame,
            PhpResponseEvent::RequestDone {
                report: PhpExecutionReport {
                    status_code: 204,
                    ..
                },
                ..
            }
        ));

        Ok(())
    }
}
