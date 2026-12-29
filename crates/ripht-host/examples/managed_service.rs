//! Launch a managed child service, report readiness and health, and drain it cleanly.
//!
//! Run from the workspace root with `RIPHT_PHP_SAPI_PREFIX` set:
//! `cargo run -p ripht-host --example managed_service`

#[cfg(unix)]
use std::num::NonZeroU64;
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use ripht_host::managed_service::{Config, Drain, Health, Service};
#[cfg(unix)]
use ripht_host::process::ProcessLaunchSpec;

#[cfg(unix)]
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let configuration = Config::new(
        ProcessLaunchSpec::new("/bin/sh").arguments(["-c", "exec sleep 30"]),
        NonZeroU64::new(1).expect("generation"),
    );
    let service = Service::launch(configuration).await?;

    service.control.report_ready().await?;
    service.control.report_health(Health::Healthy).await?;
    service
        .control
        .request_drain(Drain {
            stop_after: Some(Duration::ZERO),
            kill_after: Some(Duration::from_secs(2)),
        })
        .await?;

    let completion = service.completion.await?;
    println!("{:?}", completion.status.outcome);

    Ok(())
}

#[cfg(not(unix))]
fn main() {
    eprintln!("the managed-service example requires Unix process ownership");
}
