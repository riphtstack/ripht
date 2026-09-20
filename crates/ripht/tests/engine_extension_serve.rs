use std::error::Error;
use std::ffi::c_void;
use std::fs;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::Path;
use std::time::Duration;

use axum::routing::get;
use ripht::advanced::environment::EnvironmentBuilder;
use ripht::advanced::execution::native::{
    self, ArgInfo, Function, NativeType, PhpValue, ReturnValue,
};
use ripht::advanced::extension::{MountPrefix, Router};
use ripht::app::RuntimeIdentity;
use ripht::extension::{
    Capability, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName,
    ExtensionRegistry, ExtensionSet, ExtensionVersion, RegisteredExtensions,
};
use ripht::{App, RuntimeBundle, ShutdownRequest};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[path = "support/serve_fixture.rs"]
mod serve_fixture;

use serve_fixture::{PHP_VERSION, write_runtime_bundle};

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

struct Hello;

impl EngineExtension for Hello {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(
            ExtensionName::new("hello").expect("the extension name is valid"),
            ExtensionVersion::new(1, 0, 0),
        )
        .declares(Capability::Host)
        .declares(Capability::PhpNative)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        registry.host()?.mount(
            MountPrefix::new("/ext/hello")?,
            Router::new().route("/ping", get(|| async { "ext-route-ok" })),
        )?;

        registry.php()?.functions(&FUNCTIONS)
    }
}

fn extensions() -> Result<RegisteredExtensions, ExtensionError> {
    ExtensionSet::default().extension(Hello).build()
}

fn main() -> Result<(), Box<dyn Error>> {
    if ripht::is_worker_process() {
        ripht::run_application_worker_with(&extensions()?)?;

        return Ok(());
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> Result<(), Box<dyn Error>> {
    let temp = TempDir::new()?;
    let application_root = temp.path().join("application");
    let runtime_root = temp.path().join("runtime");

    write_application(&application_root)?;

    let fingerprint = write_runtime_bundle(&runtime_root, &std::env::current_exe()?)?;
    let bundle = RuntimeBundle::load(&runtime_root)?;
    let runtime = RuntimeIdentity::new(PHP_VERSION, fingerprint)?;
    let application =
        App::discover(&application_root)?.into_plan(EnvironmentBuilder::new().build(), runtime);
    let server = ripht::serve(application, bundle)
        .extensions(&extensions()?)
        .bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
        .start()
        .await?;
    let address = server.local_address();
    let control = server.control();

    let operation = tokio::time::timeout(Duration::from_secs(10), async {
        let native = request(address, "/").await?;
        let route = request(address, "/ext/hello/ping").await?;

        Ok::<_, Box<dyn Error>>((native, route))
    })
    .await;
    let shutdown = ShutdownRequest::graceful(
        Some("extension serve test complete".to_string()),
        Some(Duration::from_secs(1)),
        Some(Duration::from_secs(2)),
    )?;
    let cleanup = tokio::time::timeout(Duration::from_secs(5), server.shutdown(shutdown)).await;

    if !matches!(cleanup, Ok(Ok(_))) {
        let forced = ShutdownRequest::forced(Some("extension serve test cleanup".to_string()));

        tokio::time::timeout(Duration::from_secs(5), control.shutdown(forced))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "forced cleanup timed out"))??;

        return Err("graceful server cleanup did not complete".into());
    }

    let (native, route) = operation
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "extension serve timed out"))??;

    if !native.ends_with(b"native-ok") {
        return Err(format!(
            "the PHP application did not call the extension native: {}",
            String::from_utf8_lossy(&native)
        )
        .into());
    }

    if !route.ends_with(b"ext-route-ok") {
        return Err(format!(
            "the extension route was not served: {}",
            String::from_utf8_lossy(&route)
        )
        .into());
    }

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
