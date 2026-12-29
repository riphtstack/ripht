//! Real `serve` scenarios for the extension registry.
//!
//! This binary is its own PHP worker: the runtime bundle copies the test
//! executable, and a worker start re-enters `main`. It runs without the libtest
//! harness, so the process exit code is the result.

mod support;

use std::error::Error;
use std::ffi::c_void;
use std::fs;
use std::future::Future;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener};
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ripht::EnvVars;
use ripht::PhpValue;
use ripht::advanced::execution::native::{self, ArgInfo, Function, NativeType, ReturnValue};
use ripht::advanced::extension::{Router, routing};
use ripht::advanced::serve::PhpBuildServer;
use ripht::advanced::serve::{
    DevelopmentServer, HostRouterConfig, MountPrefix, PoolConfig, RouteMountError, WorkerCount,
};
use ripht::app::RuntimeIdentity;
use ripht::command::CommandStartup;
use ripht::extension::{
    Capability, Extension, ExtensionDescriptor, ExtensionError, ExtensionName, ExtensionRegistry,
    ExtensionSet, ExtensionVersion, RegisteredExtensions,
};
use ripht::{App, PhpBuild, ServeError, ServeErrorKind};
use ripht_host::ServeError as HostServeError;
use tempfile::TempDir;

use support::serve_fixture::{PHP_VERSION, request, stop, write_runtime_bundle};

const ONE: ExtensionVersion = ExtensionVersion::new(1, 0, 0);

unsafe extern "C" fn zif_ripht_ext_greeting(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation;
    // `invoke` validates them and contains Rust panics.
    let _ = unsafe {
        native::invoke(execute_data, return_value, PhpValue::Null, |_call| {
            Ok(PhpValue::string(b"native-ok".to_vec()))
        })
    };
}

static ARGINFO: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::String, 0)];

/// The worker environment key that selects the extension set the worker
/// registers. The host sets it through the application environment.
const WORKER_MODE_ENV: &str = "RIPHT_TEST_WORKER_MODE";

/// The worker mode whose only extension registers a native named `strlen`.
const COLLIDING_WORKER: &str = "collide";

/// The worker environment key naming the file that receives the error the
/// worker returns. A worker's stderr is inherited from the host, so the file is
/// how this test observes what the worker said.
const WORKER_FAILURE_LOG_ENV: &str = "RIPHT_TEST_WORKER_FAILURE_LOG";

/// How long the host may take to start workers that bootstrap normally.
///
/// The pool's default startup timeout is 10 seconds, so a `start` that neither
/// serves nor fails inside this bound is hung, not slow.
const START_BOUND: Duration = Duration::from_secs(30);

/// How long `start` may take to refuse a configuration before it spawns a worker.
///
/// A refusal happens at route validation or at the bind, and neither spawns a
/// worker, so a `start` that reaches this bound waited on something else.
const REFUSAL_BOUND: Duration = Duration::from_secs(30);

/// How long the requests of one scenario may take.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

/// How long the host may take to report a worker that fails its bootstrap.
///
/// The pool's startup timeout below is longer, so a host that waited for the
/// handshake deadline instead of noticing the exit fails this bound.
const COLLIDING_START_BOUND: Duration = Duration::from_secs(30);

const COLLIDING_STARTUP_TIMEOUT: Duration = Duration::from_secs(120);

static FUNCTIONS: [Function; 1] = [
    // SAFETY: the name and arginfo point to immutable static data, and the
    // handler uses PHP's native function calling convention.
    unsafe {
        Function::new_unchecked(
            c"ripht_ext_greeting".as_ptr(),
            zif_ripht_ext_greeting,
            ARGINFO.as_ptr().cast(),
            0,
        )
    },
];

/// Registers a native function and one route with the host.
struct Hello;

impl Extension for Hello {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(extension_name("hello"), ONE)
            .declares(Capability::Host)
            .declares(Capability::PhpNative)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        registry.host()?.mount(
            MountPrefix::new("/ext/hello")?,
            Router::new().route("/ping", routing::get(|| async { "ext-route-ok" })),
        )?;

        registry.php()?.register_functions(&FUNCTIONS)
    }
}

static COLLIDING_FUNCTIONS: [Function; 1] = [
    // SAFETY: the name and arginfo point to immutable static data, and the
    // handler uses PHP's native function calling convention. PHP refuses the
    // table because `strlen` is taken, so the handler never runs.
    unsafe {
        Function::new_unchecked(
            c"strlen".as_ptr(),
            zif_ripht_ext_greeting,
            ARGINFO.as_ptr().cast(),
            0,
        )
    },
];

/// Registers a native function named like a PHP built-in.
struct Colliding;

impl Extension for Colliding {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(extension_name("colliding"), ONE).declares(Capability::PhpNative)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        registry.php()?.register_functions(&COLLIDING_FUNCTIONS)
    }
}

/// Mounts one router under one prefix.
struct Mounting {
    name: &'static str,
    prefix: &'static str,
    router: fn() -> Router,
}

impl Mounting {
    fn new(name: &'static str, prefix: &'static str, router: fn() -> Router) -> Self {
        Self {
            name,
            prefix,
            router,
        }
    }
}

impl Extension for Mounting {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(extension_name(self.name), ONE).declares(Capability::Host)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        registry
            .host()?
            .mount(MountPrefix::new(self.prefix)?, (self.router)())
    }
}

/// Answers one host call.
struct Answering;

impl Extension for Answering {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(extension_name("answering"), ONE).declares(Capability::HostCall)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        registry
            .host_calls()?
            .register("answer", |call| async move { Ok(call.payload().clone()) })
    }
}

fn extension_name(text: &str) -> ExtensionName {
    ExtensionName::new(text).expect("the extension name is valid")
}

fn appended_router() -> Router {
    Router::new().route("/ping", routing::get(|| async { "appended-ok" }))
}

fn fallback_router() -> Router {
    Router::new().fallback(|| async { "fallback-ok" })
}

fn hello_extensions() -> Result<RegisteredExtensions, ExtensionError> {
    ExtensionSet::new().add(Hello).build()
}

fn mounted(extensions: Vec<Mounting>) -> Result<RegisteredExtensions, ExtensionError> {
    extensions
        .into_iter()
        .fold(ExtensionSet::default(), |set, extension| set.add(extension))
        .build()
}

fn colliding_extensions() -> Result<RegisteredExtensions, ExtensionError> {
    ExtensionSet::new().add(Colliding).build()
}

fn main() -> Result<(), Box<dyn Error>> {
    if ripht::advanced::serve::worker::is_worker_process() {
        return run_worker();
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

/// Runs the worker half, registering the extension set the host selected.
fn run_worker() -> Result<(), Box<dyn Error>> {
    let colliding = std::env::var_os(WORKER_MODE_ENV).is_some_and(|mode| mode == COLLIDING_WORKER);
    let extensions = if colliding {
        colliding_extensions()?
    } else {
        hello_extensions()?
    };
    let outcome = ripht::advanced::serve::run_application_worker_with(&extensions);

    if let Err(error) = &outcome
        && let Some(log) = std::env::var_os(WORKER_FAILURE_LOG_ENV)
    {
        fs::write(log, format!("{:?}\n{error}", error.kind()))?;
    }

    Ok(outcome?)
}

async fn run() -> Result<(), Box<dyn Error>> {
    let fixture = Fixture::new()?;

    serves_natives_and_routes_from_every_extensions_call(&fixture).await?;
    println!("engine_extension_serve: natives, routes, appended calls, and fallback ok");

    refuses_overlapping_mounts_before_the_listener_binds(&fixture).await?;
    println!("engine_extension_serve: overlapping mounts refused before bind ok");

    refuses_a_mount_on_the_status_path_before_the_listener_binds(&fixture).await?;
    println!("engine_extension_serve: status path overlap refused before bind ok");

    reports_an_occupied_port_as_a_host_failure(&fixture).await?;
    println!("engine_extension_serve: occupied port is a host failure ok");

    fails_startup_when_a_worker_native_collides_with_a_php_function(&fixture).await?;
    println!("engine_extension_serve: worker native collision fails startup ok");

    refuses_routes_and_host_calls_on_the_development_server(&fixture).await?;
    println!("engine_extension_serve: development server refusals ok");

    Ok(())
}

async fn refuses_routes_and_host_calls_on_the_development_server(
    fixture: &Fixture,
) -> Result<(), Box<dyn Error>> {
    let answering = ExtensionSet::new().add(Answering).build()?;
    for (registered, refused) in [(hello_extensions()?, "hello"), (answering, "answering")] {
        let server = DevelopmentServer::new(
            loopback(),
            &fixture.application_root,
            CommandStartup::default(),
            "php",
        )
        .extensions(&registered)
        .extensions(&colliding_extensions()?);

        let started = within(REFUSAL_BOUND, "the refusal", server.start()).await?;

        let Err(error) = started else {
            return Err(format!("the development server accepted {refused}").into());
        };
        assert_eq!(error.kind(), ServeErrorKind::Extensions, "{error}");
        assert_eq!(
            error.to_string(),
            format!(
                "extension {refused} registers routes or host calls, which the development server does not run: serve the app with App::serve"
            )
        );
    }
    Ok(())
}

/// One application and one runtime bundle that every scenario serves.
struct Fixture {
    _temp: TempDir,
    application_root: PathBuf,
    runtime_root: PathBuf,
    fingerprint: String,
}

impl Fixture {
    fn new() -> Result<Self, Box<dyn Error>> {
        let temp = TempDir::new()?;
        let application_root = temp.path().join("application");
        let runtime_root = temp.path().join("runtime");

        write_application(&application_root)?;

        let fingerprint = write_runtime_bundle(&runtime_root, &std::env::current_exe()?)?;

        Ok(Self {
            _temp: temp,
            application_root,
            runtime_root,
            fingerprint,
        })
    }

    /// Starts a builder for the fixture application, bound to `address`.
    fn builder(&self, address: SocketAddr) -> Result<PhpBuildServer, Box<dyn Error>> {
        self.builder_with_env_vars(address, [])
    }

    /// Starts a builder whose workers also receive `values` in their
    /// environment.
    fn builder_with_env_vars<const N: usize>(
        &self,
        address: SocketAddr,
        values: [(&str, &str); N],
    ) -> Result<PhpBuildServer, Box<dyn Error>> {
        let bundle = PhpBuild::open(&self.runtime_root)?;
        let runtime = RuntimeIdentity::new(PHP_VERSION, self.fingerprint.clone())?;
        let env_vars = EnvVars::builder().values("test", values);

        let application = ripht::advanced::app::plan(
            App::discover(&self.application_root)?,
            env_vars.build()?,
            runtime,
        )?;

        Ok(ripht::advanced::serve::serve(application, bundle).bind(address))
    }
}

fn loopback() -> SocketAddr {
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
}

/// Serves the native, a route, a second call's route, and a fallback.
async fn serves_natives_and_routes_from_every_extensions_call(
    fixture: &Fixture,
) -> Result<(), Box<dyn Error>> {
    let hello = hello_extensions()?;
    let later = mounted(vec![
        Mounting::new("appended", "/ext/appended", appended_router),
        Mounting::new("fallback", "/ext/fallback", fallback_router),
    ])?;
    let builder = fixture
        .builder(loopback())?
        .extensions(&hello)
        .extensions(&later);
    let server = within(
        START_BOUND,
        "start with working extensions",
        builder.start(),
    )
    .await??;
    let address = server.local_address();
    let control = server.control();

    let operation = within(REQUEST_BOUND, "extension serve requests", async {
        let native = request(address, "/").await?;
        let route = request(address, "/ext/hello/ping").await?;
        let appended = request(address, "/ext/appended/ping").await?;
        let fallback = request(address, "/ext/fallback/anything").await?;

        Ok::<_, Box<dyn Error>>([
            (
                "the PHP application calling the extension native",
                native,
                "native-ok",
            ),
            ("the first call's extension route", route, "ext-route-ok"),
            ("the second call's extension route", appended, "appended-ok"),
            (
                "a router fallback under its prefix",
                fallback,
                "fallback-ok",
            ),
        ])
    })
    .await;

    stop(server, control).await?;

    for (what, reply, body) in operation?? {
        expect_reply(what, &reply, body)?;
    }

    Ok(())
}

/// Two calls to `extensions` whose prefixes overlap fail in `start`, before the
/// listener binds.
///
/// The address is already bound by `probe`. A `start` that reached the bind
/// would fail with `ServeErrorKind::Host`, so `Extensions` shows the mounts were
/// refused first, and the worker pool is spawned only after the bind.
async fn refuses_overlapping_mounts_before_the_listener_binds(
    fixture: &Fixture,
) -> Result<(), Box<dyn Error>> {
    let api = mounted(vec![Mounting::new("api", "/api", appended_router)])?;
    let versioned = mounted(vec![Mounting::new("versioned", "/api/v1", appended_router)])?;
    let probe = TcpListener::bind(loopback())?;
    let builder = fixture
        .builder(probe.local_addr()?)?
        .extensions(&api)
        .extensions(&versioned);

    let error = refused(builder).await?;

    assert_eq!(error.kind(), ServeErrorKind::Extensions, "{error}");
    assert_eq!(
        error.to_string(),
        "route mounts refused: route mount /api overlaps route mount /api/v1"
    );
    assert!(
        matches!(
            source_of::<RouteMountError>(&error),
            Some(RouteMountError::Overlap { first, second, .. })
                if first.as_str() == "/api" && second.as_str() == "/api/v1"
        ),
        "{:?}",
        source_of::<RouteMountError>(&error)
    );

    Ok(())
}

/// A mount that overlaps the configured status path fails in `start`.
async fn refuses_a_mount_on_the_status_path_before_the_listener_binds(
    fixture: &Fixture,
) -> Result<(), Box<dyn Error>> {
    let status = mounted(vec![Mounting::new("status", "/_ripht", appended_router)])?;
    let router = HostRouterConfig::new(NonZeroUsize::new(1024 * 1024).expect("nonzero limit"))
        .with_status_path("/_ripht/status")?;
    let probe = TcpListener::bind(loopback())?;
    let builder = fixture
        .builder(probe.local_addr()?)?
        .router_config(router)
        .extensions(&status);

    let error = refused(builder).await?;

    assert_eq!(error.kind(), ServeErrorKind::Extensions, "{error}");
    assert!(
        matches!(
            source_of::<RouteMountError>(&error),
            Some(RouteMountError::StatusPath { prefix, status_path, .. })
                if prefix.as_str() == "/_ripht" && status_path == "/_ripht/status"
        ),
        "{:?}",
        source_of::<RouteMountError>(&error)
    );

    Ok(())
}

/// The control for the two scenarios above: valid mounts on the same occupied
/// address fail at the bind, so the probe does distinguish a refusal that
/// happens before the bind from one that happens at it.
///
/// The failure must be the host's `Bind` error for the occupied address. A
/// failure of another kind, or one that carries a `RouteMountError`, would mean
/// the control does not reach the bind.
async fn reports_an_occupied_port_as_a_host_failure(
    fixture: &Fixture,
) -> Result<(), Box<dyn Error>> {
    let api = mounted(vec![Mounting::new("api", "/api", appended_router)])?;
    let probe = TcpListener::bind(loopback())?;
    let occupied = probe.local_addr()?;
    let builder = fixture.builder(occupied)?.extensions(&api);

    let error = refused(builder).await?;

    assert_eq!(error.kind(), ServeErrorKind::Host, "{error}");
    assert!(
        error
            .to_string()
            .starts_with(&format!("binding listener {occupied}: ")),
        "{error}"
    );
    assert!(
        matches!(
            source_of::<HostServeError>(&error),
            Some(HostServeError::Bind { address, .. }) if *address == occupied
        ),
        "{:?}",
        source_of::<HostServeError>(&error)
    );
    assert!(
        source_of::<RouteMountError>(&error).is_none(),
        "{:?}",
        source_of::<RouteMountError>(&error)
    );

    Ok(())
}

/// A worker whose extension registers a native named `strlen` fails its
/// bootstrap, and the host reports that as a startup failure carrying the
/// worker's error.
///
/// The worker binary is this executable, and the application environment
/// selects the colliding extension set. PHP refuses the additional-function
/// table when it holds a taken name, so `Engine::start` returns
/// `SapiError::NativeFunctionCollision`, and the worker exits before it announces
/// readiness. The pool's startup timeout is longer than
/// `COLLIDING_START_BOUND`, so a `start` that returns inside the bound noticed
/// the exit and did not wait out the handshake.
///
/// The worker's stderr is inherited from this process. The worker writes the
/// error it returns to a file, and that file is what the last assertions read.
async fn fails_startup_when_a_worker_native_collides_with_a_php_function(
    fixture: &Fixture,
) -> Result<(), Box<dyn Error>> {
    let scratch = TempDir::new()?;
    let failure_log = scratch.path().join("worker-failure.txt");
    let failure_log_text = failure_log.to_string_lossy().into_owned();
    let pool = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .startup_timeout(COLLIDING_STARTUP_TIMEOUT)
        .build()?;
    let builder = fixture
        .builder_with_env_vars(
            loopback(),
            [
                (WORKER_MODE_ENV, COLLIDING_WORKER),
                (WORKER_FAILURE_LOG_ENV, failure_log_text.as_str()),
            ],
        )?
        .pool(pool);
    let started = Instant::now();
    let outcome = within(
        COLLIDING_START_BOUND,
        "start with a worker whose bootstrap fails",
        builder.start(),
    )
    .await?;
    let elapsed = started.elapsed();
    let error = match outcome {
        Ok(_) => return Err("start succeeded with a colliding worker native".into()),
        Err(error) => error,
    };

    println!("engine_extension_serve: colliding worker start failed after {elapsed:?}: {error}");

    assert_eq!(error.kind(), ServeErrorKind::WorkerNotReady, "{error}");
    assert!(
        error.to_string().contains(r#"native function "strlen""#),
        "{error}"
    );
    assert!(source_of::<RouteMountError>(&error).is_none());

    let worker_said = within(
        REQUEST_BOUND,
        "the colliding worker's failure log",
        written(&failure_log),
    )
    .await?;

    println!("engine_extension_serve: colliding worker reported: {worker_said}");

    assert!(worker_said.starts_with("Worker\n"), "{worker_said}");
    assert!(
        worker_said.contains(r#"native function "strlen""#),
        "{worker_said}"
    );
    assert!(
        worker_said.contains("starting the PHP engine"),
        "{worker_said}"
    );

    Ok(())
}

/// Runs `future` and fails with a timeout error naming `what` after `bound`.
async fn within<T>(bound: Duration, what: &str, future: impl Future<Output = T>) -> io::Result<T> {
    tokio::time::timeout(bound, future).await.map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!("{what} did not finish within {bound:?}"),
        )
    })
}

/// Waits for `path` to hold text. The worker writes it after its stream has
/// already ended, so `start` can return before the write lands.
async fn written(path: &Path) -> String {
    loop {
        match fs::read_to_string(path) {
            Ok(text) if !text.is_empty() => return text,
            _ => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
}

/// Starts `builder` and returns the error that `start` reports.
async fn refused(builder: PhpBuildServer) -> Result<ServeError, Box<dyn Error>> {
    match within(REFUSAL_BOUND, "a refused start", builder.start()).await? {
        Ok(_) => Err("start succeeded, but it should have failed".into()),
        Err(error) => Ok(error),
    }
}

/// Finds the first error of type `T` in the source chain of `error`.
fn source_of<T: Error + 'static>(error: &ServeError) -> Option<&T> {
    let mut source = error.source();

    while let Some(current) = source {
        if let Some(found) = current.downcast_ref::<T>() {
            return Some(found);
        }

        source = current.source();
    }

    None
}

fn expect_reply(what: &str, reply: &[u8], body: &str) -> Result<(), Box<dyn Error>> {
    if reply.starts_with(b"HTTP/1.1 200") && reply.ends_with(body.as_bytes()) {
        return Ok(());
    }

    Err(format!(
        "{what} did not answer 200 with {body:?}: {}",
        String::from_utf8_lossy(reply)
    )
    .into())
}

fn write_application(root: &Path) -> io::Result<()> {
    fs::create_dir_all(root.join("public"))?;
    fs::write(
        root.join("composer.json"),
        r#"{"name":"ripht/engine-extension-test"}"#,
    )?;
    fs::write(
        root.join("public/index.php"),
        "<?php echo ripht_ext_greeting();",
    )
}
