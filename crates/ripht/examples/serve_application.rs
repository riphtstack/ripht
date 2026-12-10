//! Serves a discovered PHP application through the root Ripht facade.
//!
//! Package this executable as the selected runtime bundle's worker artifact.
//! A host with product-specific bootstrap or routing uses
//! `ripht::advanced::serve::ServerBuilder`.
//!
//! Run: `cargo run -p ripht --example serve_application --features serve -- <app> <runtime-generation>`

use std::error::Error;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::time::Duration;

use ripht::Environment;
use ripht::app::RuntimeIdentity;
use ripht::{App, PhpBuild, ShutdownRequest};
fn main() -> Result<(), Box<dyn Error>> {
    if ripht::advanced::serve::is_worker_process() {
        ripht::advanced::serve::run_application_worker()?;
        return Ok(());
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> Result<(), Box<dyn Error>> {
    let mut arguments = std::env::args_os().skip(1);
    let application_root = PathBuf::from(arguments.next().ok_or("missing application path")?);
    let runtime_root = PathBuf::from(arguments.next().ok_or("missing runtime path")?);
    if arguments.next().is_some() {
        return Err("expected exactly two arguments".into());
    }

    let bundle = PhpBuild::open(runtime_root)?;
    let runtime = RuntimeIdentity::new(
        bundle.metadata().php_version(),
        bundle.metadata().runtime_fingerprint(),
    )?;
    let application = ripht::advanced::app::plan(
        App::discover(&application_root)?,
        Environment::builder().build()?,
        runtime,
    )?;
    let shutdown = ShutdownRequest::graceful()
        .reason("interrupt")
        .drain(Duration::from_secs(5))
        .deadline(Duration::from_secs(10))
        .build()?;
    let server = ripht::advanced::serve::serve(application, bundle)
        .bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8080)))
        .start()
        .await?;
    let control = server.control();
    let operation = async {
        let snapshot = control.snapshot()?;
        println!(
            "listening on http://{} with {} worker(s)",
            server.local_address(),
            snapshot.workers().len()
        );
        tokio::signal::ctrl_c().await?;
        Ok::<_, Box<dyn Error>>(())
    }
    .await;
    let cleanup = server.shutdown(shutdown).await;

    match (operation, cleanup) {
        (Ok(()), Ok(_)) => Ok(()),
        (Err(operation), Ok(_)) => Err(operation),
        (Ok(()), Err(cleanup)) => Err(Box::new(cleanup)),
        (Err(operation), Err(cleanup)) => {
            Err(format!("{operation}; server cleanup failed: {cleanup}").into())
        }
    }
}
