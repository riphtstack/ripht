use std::error::Error;
use std::fs;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::Path;
use std::time::Duration;

use ripht::advanced::environment::EnvironmentBuilder;
use ripht::app::RuntimeIdentity;
use ripht::{App, RuntimeBundle, ShutdownPhase, ShutdownRequest, TraceSelection};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[path = "support/serve_fixture.rs"]
mod serve_fixture;

use serve_fixture::{PHP_VERSION, write_runtime_bundle};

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
    let application_root = temp.path().join("application");
    let runtime_root = temp.path().join("runtime");
    write_application(&application_root)?;
    let fingerprint = write_runtime_bundle(&runtime_root, &std::env::current_exe()?)?;

    let bundle = RuntimeBundle::load(&runtime_root)?;
    let runtime = RuntimeIdentity::new(PHP_VERSION, fingerprint)?;
    let application =
        App::discover(&application_root)?.into_plan(EnvironmentBuilder::new().build(), runtime);
    let shutdown = ShutdownRequest::graceful(
        Some("stable facade test complete".to_string()),
        Some(Duration::from_secs(1)),
        Some(Duration::from_secs(2)),
    )?;
    let forced_shutdown = ShutdownRequest::forced(Some("stable facade test timeout".to_string()));
    let server = ripht::serve(application, bundle)
        .bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
        .trace_selection(TraceSelection::new(vec!["strtoupper".to_string()], vec![]))
        .start()
        .await?;
    let address = server.local_address();
    let control = server.control();

    let operation = tokio::time::timeout(Duration::from_secs(5), async {
        let generation = control
            .set_trace_selection(TraceSelection::new(vec!["strtoupper".to_string()], vec![]))
            .await?;
        if generation < 2 {
            return Err("post-start trace generation did not advance".into());
        }

        let response = request(address).await?;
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
    match operation {
        Ok(operation) => operation?,
        Err(timeout) => return Err(timeout.into()),
    }

    Ok(())
}

async fn request(address: SocketAddr) -> io::Result<Vec<u8>> {
    let mut stream = tokio::net::TcpStream::connect(address).await?;
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await?;
    Ok(response)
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
