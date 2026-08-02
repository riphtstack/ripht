use std::fs::{File, OpenOptions};
use std::io::Write;
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ripht_php_sapi::RiphtSapi;
use ripht_server::{
    DynamicRequest, HostRouterConfig, HostRuntime, PROTOCOL_VERSION, PhpRequestFrame, PoolConfig,
    ResolverConfig, RestartPolicy, RuntimeAdapter, RuntimeError, ServeResolver, WorkerCommand,
    WorkerCount, WorkerInit, WorkerReady, WorkerResponseFrame, host_router, read_frame,
    serve_router, write_frame,
};
use ripht_server_sapi::{WorkerInput, WorkerResponseSession, execution_context};
use serde::{Deserialize, Serialize};

#[derive(Clone, Deserialize, Serialize)]
struct DemoInit {
    application: String,
}

struct PhpAdapter {
    report_file: Option<ReportFile>,
}

impl RuntimeAdapter<DynamicRequest> for PhpAdapter {
    type Payload = PhpRequestFrame;
    type Response = ();

    fn project(&mut self, request: DynamicRequest) -> Result<Self::Payload, RuntimeError> {
        PhpRequestFrame::try_from_dynamic(request).map_err(Into::into)
    }

    fn emit(&mut self, frame: &WorkerResponseFrame) -> Result<(), RuntimeError> {
        if let (Some(report_file), WorkerResponseFrame::RequestDone { .. }) =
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
        return worker();
    }

    let mut address = "127.0.0.1:9088".to_string();
    let mut report_file = None;
    let mut root = None;
    let mut args = std::env::args().skip(1);
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--addr" => address = args.next().ok_or("--addr requires a value")?,
            "--root" => root = Some(PathBuf::from(args.next().ok_or("--root requires a value")?)),
            "--report-file" => {
                report_file = Some(PathBuf::from(
                    args.next().ok_or("--report-file requires a value")?,
                ));
            }
            _ => return Err(format!("unknown argument: {argument}").into()),
        }
    }
    let root = root.ok_or("--root is required")?;
    let report_file = report_file.map(ReportFile::open).transpose()?;

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve(address, root, report_file))
}

async fn serve(
    address: String,
    root: PathBuf,
    report_file: Option<ReportFile>,
) -> Result<(), Box<dyn std::error::Error>> {
    let resolver = ServeResolver::new(&root, &ResolverConfig::default())?;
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
                application: "sink-http".to_string(),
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
    eprintln!("sink-http listening on {}", listener.local_addr()?);

    serve_router(listener, router, std::future::pending()).await?;
    Ok(())
}

fn worker() -> Result<(), Box<dyn std::error::Error>> {
    let mut input = std::io::stdin();
    let init: WorkerInit<DemoInit> = read_frame(&mut input)?.ok_or("missing worker init")?;
    let pid = NonZeroU32::new(std::process::id()).ok_or("zero PID")?;
    let identity = ripht_server::WorkerIdentity::new(init.slot_id, init.generation, pid);
    let output = SharedOutput::default();
    write_frame(
        &mut output.clone(),
        &WorkerReady {
            protocol: PROTOCOL_VERSION,
            identity,
        },
    )?;
    let input = WorkerInput::<PhpRequestFrame>::spawn(input, identity)?;
    let php = RiphtSapi::instance();

    while let Some(request) = input.next_request()? {
        let request_id = request.request_id();
        let request_identity = request.identity();
        let (payload, options) = request.into_payload_and_options();
        let context = execution_context(&payload)?;
        let mut session = WorkerResponseSession::new(output.clone(), request_id, request_identity);
        let sink = session.take_sink()?;
        let report = php.execute_with_sink_and_options(context, sink, options)?;
        let completed = input.complete(request_id, request_identity)?;
        session.complete(report, completed)?;
    }
    input.join()?;

    Ok(())
}

#[derive(Clone)]
struct ReportFile(Arc<Mutex<File>>);

impl ReportFile {
    fn open(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;

        Ok(Self(Arc::new(Mutex::new(file))))
    }

    fn append(&self, frame: &WorkerResponseFrame) -> Result<(), RuntimeError> {
        let mut file = self
            .0
            .lock()
            .map_err(|_| RuntimeError::Io(std::io::Error::other("report file lock poisoned")))?;

        serde_json::to_writer(&mut *file, frame)
            .map_err(|error| RuntimeError::Io(std::io::Error::other(error)))?;
        file.write_all(b"\n")?;
        file.flush()?;

        Ok(())
    }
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

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU32, NonZeroU64};

    use ripht_server::{RuntimeAdapter, WorkerExecutionReport, WorkerIdentity};
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn report_file_contains_only_request_done_frames() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempdir()?;
        let path = temp.path().join("request-done.jsonl");
        let mut adapter = PhpAdapter {
            report_file: Some(ReportFile::open(&path)?),
        };
        let identity = WorkerIdentity::new(2, NonZeroU64::MIN, NonZeroU32::MIN);

        adapter.emit(&WorkerResponseFrame::Body {
            request_id: 41,
            identity,
            bytes: b"before".to_vec(),
        })?;
        adapter.emit(&WorkerResponseFrame::RequestDone {
            request_id: 41,
            identity,
            report: WorkerExecutionReport::success(204),
            shutdown: None,
        })?;

        let contents = std::fs::read_to_string(path)?;
        let lines = contents.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), 1);

        let frame = serde_json::from_str::<WorkerResponseFrame>(lines[0])?;
        assert!(matches!(
            frame,
            WorkerResponseFrame::RequestDone {
                request_id: 41,
                report: WorkerExecutionReport {
                    status_code: 204,
                    ..
                },
                ..
            }
        ));

        Ok(())
    }
}
