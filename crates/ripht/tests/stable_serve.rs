use std::error::Error;
use std::fs;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::num::NonZeroU32;
use std::path::Path;
use std::time::Duration;

use ripht::EnvVars;
use ripht::advanced::serve::{PoolConfig, WorkerCount};
use ripht::app::RuntimeIdentity;
use ripht::host::HostFact;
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
        runtime.clone(),
    )?;
    the_configuration_of_a_plan_serves_unless_the_builder_overrides_it(
        &application_root,
        &bundle,
        &runtime,
    )
    .await?;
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

async fn the_configuration_of_a_plan_serves_unless_the_builder_overrides_it(
    root: &Path,
    bundle: &PhpBuild,
    runtime: &RuntimeIdentity,
) -> Result<(), Box<dyn Error>> {
    let configuration = root.join("ripht.toml");
    fs::write(
        &configuration,
        "[serve]\nworkers = 2\n[serve.trace]\ninclude = [\"strtoupper\"]\n",
    )?;
    let serve = || -> Result<_, Box<dyn Error>> {
        let application = ripht::advanced::app::plan(
            App::discover(root)?.load_config()?,
            EnvVars::builder().build()?,
            runtime.clone(),
        )?;
        Ok(ripht::advanced::serve::serve(application, bundle.clone())
            .bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))))
    };
    let configured = serve()?;
    let overridden = serve()?
        .pool(PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN)).build()?)
        .trace_patterns(TracePatterns::from_lists(
            vec!["strtolower".to_owned()],
            vec![],
        ));

    for (server, workers, traced) in [
        (configured, 2, ["strtoupper"]),
        (overridden, 1, ["strtolower"]),
    ] {
        let server = server.start().await?;
        let control = server.control();
        let mut facts = control.subscribe_facts();
        request(server.local_address(), "/").await?;
        let names = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let HostFact::RequestTraced(request) = facts.receive().await? {
                    return Ok::<_, Box<dyn Error>>(request.trace.names.clone());
                }
            }
        })
        .await;
        let started = control.snapshot()?.workers().len();
        stop(server, control).await?;

        assert_eq!(started, workers);
        assert_eq!(names??, traced);
    }
    fs::remove_file(configuration)?;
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
        "<?php echo strtolower(strtoupper($_GET['text'] ?? 'STABLE-SERVE-OK'));",
    )
}
