//! Boots a generic application from an application bundle.
//!
//! The application is written to a directory, packed with `ripht-build`,
//! extracted by an `ApplicationCache`, and served from the extracted root
//! after the source directory is deleted, so the response can only come from
//! the bundle. The worker's `extension_dir` is the runtime bundle's
//! `lib/php/extensions`.

use std::error::Error;
use std::fs;
use std::io::{self, Cursor};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::Path;
use std::time::Duration;

use ripht::advanced::environment::EnvironmentBuilder;
use ripht::app::RuntimeIdentity;
use ripht::{App, RuntimeBundle};
use ripht_build::{
    ApplicationBundleBuilder, ApplicationBundleLimits, ApplicationCache, ExtractionDisposition,
};
use tempfile::TempDir;

mod support;

use support::serve_fixture::{PHP_VERSION, request, stop, write_runtime_bundle};

const ENTRYPOINT: &str = "public/index.php";
const LIMITS: ApplicationBundleLimits = ApplicationBundleLimits {
    max_entries: 1_000,
    max_depth: 16,
    max_file_bytes: 1 << 20,
    max_total_bytes: 8 << 20,
};

fn main() -> Result<(), Box<dyn Error>> {
    if ripht::is_worker_process() {
        ripht::run_application_worker()?;
        return Ok(());
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> Result<(), Box<dyn Error>> {
    let temp = TempDir::new()?;
    let source_root = temp.path().join("source");
    let runtime_root = temp.path().join("runtime");

    write_application(&source_root)?;

    let mut archive = Vec::new();
    let bundle =
        ApplicationBundleBuilder::new(&source_root, ENTRYPOINT, LIMITS).write_to(&mut archive)?;

    fs::remove_dir_all(&source_root)?;

    let cache = ApplicationCache::open(temp.path().join("cache"), LIMITS)?;
    let extracted = cache.extract(Cursor::new(&archive))?;

    if extracted.id() != bundle.id() || extracted.disposition() != ExtractionDisposition::Published
    {
        return Err("the first extraction did not publish the bundle".into());
    }

    let warm = cache.extract_expecting(bundle.id(), Cursor::new(Vec::new()))?;

    if warm.disposition() != ExtractionDisposition::Reused || warm.root() != extracted.root() {
        return Err("the second start did not reuse the extracted directory".into());
    }

    cache.verify(extracted.id(), bundle.manifest())?;

    let fingerprint = write_runtime_bundle(&runtime_root, &std::env::current_exe()?)?;
    let runtime_bundle = RuntimeBundle::load(&runtime_root)?;
    let runtime = RuntimeIdentity::new(PHP_VERSION, fingerprint)?;
    let application =
        App::discover(extracted.root())?.into_plan(EnvironmentBuilder::new().build(), runtime);
    let server = ripht::serve(application, runtime_bundle)
        .bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
        .start()
        .await?;
    let address = server.local_address();
    let control = server.control();

    let expected = format!(
        "bundle-serve-ok|{}",
        fs::canonicalize(&runtime_root)?
            .join("lib/php/extensions")
            .display()
    );

    let operation = tokio::time::timeout(Duration::from_secs(5), async {
        let response = request(address, "/").await?;

        if !response.ends_with(expected.as_bytes()) {
            return Err(format!(
                "unexpected HTTP response: {}",
                String::from_utf8_lossy(&response)
            )
            .into());
        }

        Ok::<_, Box<dyn Error>>(())
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "bundle serve operation timed out"));

    stop(server, control).await?;

    match operation {
        Ok(operation) => operation?,
        Err(timeout) => return Err(timeout.into()),
    }

    Ok(())
}

fn write_application(root: &Path) -> io::Result<()> {
    fs::create_dir_all(root.join("public"))?;
    fs::write(
        root.join("composer.json"),
        r#"{"name":"ripht/application-bundle-test"}"#,
    )?;
    fs::write(
        root.join(ENTRYPOINT),
        "<?php echo strtolower(strtoupper('BUNDLE-SERVE-OK')), '|', ini_get('extension_dir');",
    )
}
