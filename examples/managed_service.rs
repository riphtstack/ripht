#[cfg(unix)]
use std::num::NonZeroU64;
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use ripht_host::managed_service::{
    ManagedService, ManagedServiceConfig, ManagedServiceDrain, ManagedServiceHealth,
};
#[cfg(unix)]
use ripht_host::process::ProcessLaunchSpec;

#[cfg(unix)]
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let configuration = ManagedServiceConfig::new(
        ProcessLaunchSpec::new("/bin/sh").arguments(["-c", "exec sleep 30"]),
        NonZeroU64::new(1).expect("generation"),
    );
    let service = ManagedService::launch(configuration).await?;

    service.controller.report_ready().await?;
    service
        .controller
        .report_health(ManagedServiceHealth::Healthy)
        .await?;
    service
        .controller
        .request_drain(ManagedServiceDrain {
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
