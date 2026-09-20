//! Real `serve` scenarios for the extension registry.
//!
//! This binary is its own PHP worker: the runtime bundle copies the test
//! executable, and a worker start re-enters `main`. It runs without the libtest
//! harness, so the process exit code is the result.

mod support;

use std::error::Error;
use std::ffi::c_void;
use std::fs;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ripht::advanced::environment::EnvironmentBuilder;
use ripht::advanced::execution::native::{
    self, ArgInfo, Function, NativeType, PhpValue, ReturnValue,
};
use ripht::advanced::extension::{MountPrefix, Router, routing};
use ripht::advanced::serve::{HostRouterConfig, RouteMountError, with_router};
use ripht::app::RuntimeIdentity;
use ripht::extension::{
    Capability, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName,
    ExtensionRegistry, ExtensionSet, ExtensionVersion, RegisteredExtensions,
};
use ripht::{
    App, RunningServer, RuntimeBundle, ServeBuilder, ServeError, ServeErrorKind, ServerControl,
    ShutdownPhase, ShutdownRequest,
};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use support::serve_fixture::{PHP_VERSION, write_runtime_bundle};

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

impl EngineExtension for Hello {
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

        registry.php()?.functions(&FUNCTIONS)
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

impl EngineExtension for Mounting {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(extension_name(self.name), ONE).declares(Capability::Host)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        registry
            .host()?
            .mount(MountPrefix::new(self.prefix)?, (self.router)())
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
    ExtensionSet::default().extension(Hello).build()
}

fn mounted(extensions: Vec<Mounting>) -> Result<RegisteredExtensions, ExtensionError> {
    extensions
        .into_iter()
        .fold(ExtensionSet::default(), |set, extension| {
            set.extension(extension)
        })
        .build()
}

fn main() -> Result<(), Box<dyn Error>> {
    if ripht::is_worker_process() {
        ripht::run_application_worker_with(&hello_extensions()?)?;

        return Ok(());
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run())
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
    fn builder(&self, address: SocketAddr) -> Result<ServeBuilder, Box<dyn Error>> {
        let bundle = RuntimeBundle::load(&self.runtime_root)?;
        let runtime = RuntimeIdentity::new(PHP_VERSION, self.fingerprint.clone())?;
        let application = App::discover(&self.application_root)?
            .into_plan(EnvironmentBuilder::new().build(), runtime);

        Ok(ripht::serve(application, bundle).bind(address))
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
    let server = fixture
        .builder(loopback())?
        .extensions(&hello)
        .extensions(&later)
        .start()
        .await?;
    let address = server.local_address();
    let control = server.control();

    let operation = tokio::time::timeout(Duration::from_secs(10), async {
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
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "extension serve timed out"));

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
            route_mount_error(&error),
            Some(RouteMountError::Overlap { first, second })
                if first.as_str() == "/api" && second.as_str() == "/api/v1"
        ),
        "{:?}",
        route_mount_error(&error)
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
    let builder = with_router(fixture.builder(probe.local_addr()?)?, router).extensions(&status);

    let error = refused(builder).await?;

    assert_eq!(error.kind(), ServeErrorKind::Extensions, "{error}");
    assert!(
        matches!(
            route_mount_error(&error),
            Some(RouteMountError::StatusPath { prefix, status_path })
                if prefix.as_str() == "/_ripht" && status_path == "/_ripht/status"
        ),
        "{:?}",
        route_mount_error(&error)
    );

    Ok(())
}

/// The control for the two scenarios above: valid mounts on the same occupied
/// address fail at the bind, so the probe does distinguish a refusal that
/// happens before the bind from one that happens at it.
async fn reports_an_occupied_port_as_a_host_failure(
    fixture: &Fixture,
) -> Result<(), Box<dyn Error>> {
    let api = mounted(vec![Mounting::new("api", "/api", appended_router)])?;
    let probe = TcpListener::bind(loopback())?;
    let builder = fixture.builder(probe.local_addr()?)?.extensions(&api);

    let error = refused(builder).await?;

    assert_eq!(error.kind(), ServeErrorKind::Host, "{error}");
    assert!(route_mount_error(&error).is_none());

    Ok(())
}

async fn refused(builder: ServeBuilder) -> Result<ServeError, Box<dyn Error>> {
    match builder.start().await {
        Ok(_) => Err("start succeeded, but the extension routes should be refused".into()),
        Err(error) => Ok(error),
    }
}

/// Finds the host's route-mount refusal in the source chain of `error`.
fn route_mount_error(error: &ServeError) -> Option<&RouteMountError> {
    let mut source = error.source();

    while let Some(current) = source {
        if let Some(found) = current.downcast_ref::<RouteMountError>() {
            return Some(found);
        }

        source = current.source();
    }

    None
}

/// Shuts `server` down gracefully and checks that it reached `Stopped`.
///
/// A graceful shutdown that does not complete is forced, and the timeout is
/// reported after the forced cleanup.
async fn stop(server: RunningServer, control: ServerControl) -> Result<(), Box<dyn Error>> {
    let shutdown = ShutdownRequest::graceful(
        Some("extension serve test complete".to_string()),
        Some(Duration::from_secs(1)),
        Some(Duration::from_secs(2)),
    )?;
    let forced_shutdown = ShutdownRequest::forced(Some("extension serve test timeout".to_string()));
    let cleanup = tokio::time::timeout(Duration::from_secs(5), server.shutdown(shutdown)).await;
    let outcome = match cleanup {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(cleanup)) => return Err(Box::new(cleanup)),
        Err(_) => {
            tokio::time::timeout(Duration::from_secs(5), control.shutdown(forced_shutdown))
                .await
                .map_err(|_| {
                    io::Error::new(io::ErrorKind::TimedOut, "forced server cleanup timed out")
                })??;

            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "graceful server cleanup timed out",
            )
            .into());
        }
    };

    assert_eq!(outcome.snapshot.phase, ShutdownPhase::Stopped);

    Ok(())
}

async fn request(address: SocketAddr, path: &str) -> io::Result<Vec<u8>> {
    let mut stream = tokio::net::TcpStream::connect(address).await?;
    let head = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");

    stream.write_all(head.as_bytes()).await?;

    let mut response = Vec::new();

    stream.read_to_end(&mut response).await?;

    Ok(response)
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
