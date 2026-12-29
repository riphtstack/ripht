//! A PHP application served end to end: real files on disk in, HTTP out.
//!
//! Serves `examples/fixtures`, an application in the auto-routed controller shape. Its
//! front controller does *auto-routing* — the URL picks a controller file, the
//! next segment names a method on the class that file declares, and the rest
//! become that method's arguments. The controllers are plain classes holding
//! no dispatch code, and they live outside the public root, so none of them is
//! reachable as a file. Beside them sits one classic single-file endpoint, the
//! classic shape the same host also serves.
//!
//! Static files never reach PHP; the host answers them in-process, before
//! reserving a worker.
//!
//! Run from the workspace root with `RIPHT_PHP_SAPI_PREFIX` set:
//! `cargo run -p ripht-host --example php_host`
//! `cargo run -p ripht-host --example php_host -- --mode script-file`
//! `cargo run -p ripht-host --example php_host -- --address 127.0.0.1:9088 --root crates/ripht-host/examples/fixtures --mode front-controller`
//!
//! ```text
//! request                     front-controller            script-file
//! /about.html                 static, text/html           static, text/html
//! /status.json                static, json                static, json
//! /                           Home::index()               Home::index()
//! /about                      Home::about()               404
//! /api/v1/users/getUsers        Api\V1\Users::getUsers()      404
//! /api/v1/users.php/getUsers    the same, extension ignored 404
//! /api/v1/users/getUser/2       Api\V1\Users::getUser('2')    404
//! /api/v1/ping.php            the single-file endpoint    the same
//! /api/v1/ping.php/xyz        router 404                  ping.php, PATH_INFO=/xyz
//! ```
//!
//! The two modes ask different questions. Front-controller mode sends anything
//! it cannot find on disk to one script and leaves `PATH_INFO` empty, so the
//! application owns routing — which is how the front-controller column works at
//! all. Script-file mode resolves a `.php` file from the path itself and hands
//! the remainder over as `PATH_INFO`, which suits one-file-per-endpoint code
//! and cannot reach a controller that is not a file under the public root.

use std::num::{NonZeroU32, NonZeroUsize};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ripht_host::{
    DynamicRequest, HostRouterConfig, HostRuntime, PhpRequestPayload, PhpResponseEvent, PoolConfig,
    ResolverConfig, RestartPolicy, RuntimeAdapter, RuntimeError, ServeMode, ServeResolver,
    ShutdownRequest, WorkerCommand, WorkerCount, host_router, project_request, serve_router,
};
use serde::{Deserialize, Serialize};

mod private_php_worker {
    use std::fmt;

    use super::DemoInit;
    use ripht_php_sapi::{Engine, SapiConfig, SapiError};
    use ripht_php_worker::{
        PhpWorker, WorkerEngine, WorkerRuntimeIdentity, WorkerRuntimeIdentityError,
        is_trace_observer_requested,
    };

    #[derive(Debug)]
    enum BootstrapError {
        RuntimeIdentity(WorkerRuntimeIdentityError),
        EngineStartup(SapiError),
    }

    impl fmt::Display for BootstrapError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::RuntimeIdentity(error) => {
                    write!(formatter, "validating runtime identity: {error}")
                }
                Self::EngineStartup(error) => {
                    write!(formatter, "starting the PHP engine: {error}")
                }
            }
        }
    }

    impl std::error::Error for BootstrapError {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            match self {
                Self::RuntimeIdentity(error) => Some(error),
                Self::EngineStartup(error) => Some(error),
            }
        }
    }

    impl From<WorkerRuntimeIdentityError> for BootstrapError {
        fn from(error: WorkerRuntimeIdentityError) -> Self {
            Self::RuntimeIdentity(error)
        }
    }

    impl From<SapiError> for BootstrapError {
        fn from(error: SapiError) -> Self {
            Self::EngineStartup(error)
        }
    }

    pub(super) fn run() -> Result<(), Box<dyn std::error::Error>> {
        Engine::configure(
            SapiConfig::new()
                .sapi_name("embed")
                .function_tracing(is_trace_observer_requested()),
        )?;
        // The bootstrap owns engine startup, so a worker that cannot start its
        // engine never announces itself ready.
        PhpWorker::new(|_init: DemoInit| {
            Engine::start()?;
            Ok::<_, BootstrapError>(WorkerEngine::new(WorkerRuntimeIdentity::try_new(
                "fixture:php-host",
                "fixture",
                Vec::new(),
            )?))
        })
        .serve()?;

        Ok(())
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct DemoInit {
    application: String,
}

struct PhpAdapter;

impl RuntimeAdapter<DynamicRequest> for PhpAdapter {
    type Payload = PhpRequestPayload;
    type Response = ();

    fn project(&mut self, request: DynamicRequest) -> Result<Self::Payload, RuntimeError> {
        project_request(request).map_err(Into::into)
    }

    fn emit(&mut self, _event: &PhpResponseEvent) -> Result<(), RuntimeError> {
        Ok(())
    }

    fn finish(self) -> Result<Self::Response, RuntimeError> {
        Ok(())
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if ripht_php_worker::is_worker_process() {
        return private_php_worker::run();
    }

    let mut address = "127.0.0.1:9088".to_string();
    let mut root = PathBuf::from(DEFAULT_ROOT);
    let mut mode = ServeMode::FrontController;
    let mut args = std::env::args().skip(1);
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--address" => address = value(&mut args, "--address")?,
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
            _ => return Err(format!("unknown argument: {argument}").into()),
        }
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve(address, root, mode))
}

/// The fixture application, resolved against this crate rather than the
/// working directory, so the example runs from anywhere.
const DEFAULT_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/fixtures");

/// Takes a flag's value, refusing to accept the next flag as one.
///
/// `--root --mode script-file` is refused rather than taking `--mode` as the
/// document root and serving a directory that does not exist.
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
) -> Result<(), Box<dyn std::error::Error>> {
    let mut resolver_config = ResolverConfig::default();
    resolver_config.mode = mode;
    let resolver = ServeResolver::new(&root, &resolver_config)?;
    let command = WorkerCommand::new(std::env::current_exe()?)?
        .env(ripht_php_worker::WORKER_ENV, ripht_php_worker::WORKER_TOKEN);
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
        || PhpAdapter,
        HostRouterConfig::new(NonZeroUsize::new(128 * 1024 * 1024).ok_or("body limit")?),
    );
    let listener = tokio::net::TcpListener::bind(&address).await?;
    let mode = match mode {
        ServeMode::FrontController => "front-controller",
        ServeMode::ScriptFile => "script-file",
        ServeMode::DevelopmentServer => "development-server",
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
        .shutdown(
            ShutdownRequest::graceful()
                .reason("server signal")
                .drain(Duration::from_millis(100))
                .deadline(Duration::from_secs(2))
                .build()?,
        )
        .await;
    serve_result?;
    shutdown_result?;
    Ok(())
}
