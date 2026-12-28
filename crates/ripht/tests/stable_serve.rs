use std::error::Error;
use std::fs;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::Path;
use std::time::Duration;

use ripht::EnvVars;
use ripht::app::RuntimeIdentity;
use ripht::{App, PhpBuild, TracePatterns};
use tempfile::TempDir;

mod support;

use support::serve_fixture::{PHP_VERSION, request, stop, write_runtime_bundle};

fn main() -> Result<(), Box<dyn Error>> {
    if ripht::advanced::serve::worker::is_worker_process() {
        ripht::advanced::serve::run_application_worker()?;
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

    let bundle = PhpBuild::open(&runtime_root)?;
    let runtime = RuntimeIdentity::new(PHP_VERSION, fingerprint)?;
    let application = ripht::advanced::app::plan(
        App::discover(&application_root)?,
        EnvVars::builder().build()?,
        runtime,
    )?;
    let server = ripht::advanced::serve::serve(application, bundle)
        .bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
        .trace_patterns(TracePatterns::from_lists(
            vec!["strtoupper".to_string()],
            vec![],
        ))
        .start()
        .await?;
    let address = server.local_address();
    let control = server.control();

    let operation = tokio::time::timeout(Duration::from_secs(5), async {
        let generation = control
            .set_trace_patterns(TracePatterns::from_lists(
                vec!["strtoupper".to_string()],
                vec![],
            ))
            .await?;
        if generation < 2 {
            return Err("post-start trace generation did not advance".into());
        }

        let response = request(address, "/").await?;
        if !response.ends_with(b"stable-serve-ok") {
            return Err(format!(
                "unexpected HTTP response: {}",
                String::from_utf8_lossy(&response)
            )
            .into());
        }

        Ok::<_, Box<dyn Error>>(())
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "stable serve operation timed out"));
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
        r#"{"name":"ripht/stable-serve-test"}"#,
    )?;
    fs::write(
        root.join("public/index.php"),
        "<?php echo strtolower(strtoupper('STABLE-SERVE-OK'));",
    )
}
