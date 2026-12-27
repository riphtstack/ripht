//! Supervise a single child service with graceful drain, forced-stop deadlines,
//! health and readiness tracking, and process-group cleanup whose result is
//! reported.
//!
//! Use this module when your host runs a long-lived child process (such as a
//! PHP queue supervisor, scheduler, or custom daemon) and needs a clean way to
//! track its lifecycle from startup through shutdown without polling timers.
//!
//! Calling [`ManagedService::launch`] spawns the child inside its own Unix
//! session and starts a dedicated Tokio task that sleeps until a command
//! arrives, `SIGCHLD` fires, or a drain/kill deadline expires. It returns three
//! handles:
//!
//! - [`ManagedService::controller`] ([`ManagedServiceController`]): a cloneable
//!   handle for reporting readiness/health, reading captured output, or
//!   requesting graceful drain and stop.
//! - [`ManagedService::status`]: a [`tokio::sync::watch::Receiver`] that
//!   publishes [`ManagedServiceStatus`] snapshots only when state actually
//!   changes.
//! - [`ManagedService::completion`] ([`ManagedServiceWait`]): a future that
//!   resolves once the child and its process group have been reaped and cleaned
//!   up, returning a [`ManagedServiceCompletion`].
//!
//! To let the child process itself report readiness, health, or stop
//! acceptance back to this supervisor over an authenticated local socket, pair
//! [`ManagedService`] with [`crate::service_endpoint::Endpoint`].
//!
//! # Example
//!
//! ```rust,no_run
//! use std::num::NonZeroU64;
//! use std::time::Duration;
//! use ripht_host::managed_service::{
//!     ManagedService, ManagedServiceConfig, ManagedServiceStop,
//! };
//! use ripht_host::process::ProcessLaunchSpec;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let spec = ProcessLaunchSpec::new("/bin/sleep")
//!     .arguments(["30"])
//!     .capture_output(true);
//! let config = ManagedServiceConfig::new(spec, NonZeroU64::new(1).unwrap());
//!
//! let service = ManagedService::launch(config).await?;
//! service.controller.report_ready().await?;
//!
//! // Ask the child to stop gracefully, escalating to SIGKILL after 5 seconds.
//! service
//!     .controller
//!     .request_stop(ManagedServiceStop::Graceful {
//!         kill_after: Some(Duration::from_secs(5)),
//!     })
//!     .await?;
//!
//! let completed = service.completion.await?;
//! println!("final phase: {:?}", completed.status.phase);
//! # Ok(())
//! # }
//! ```

mod actor;
mod failure_guard;
mod state;
mod types;

pub use actor::{ManagedService, ManagedServiceController, ManagedServiceWait};
pub use failure_guard::{
    ManagedServiceCleanup, ManagedServiceCleanupError, ManagedServiceFailureGuard,
};
pub use types::{
    ManagedServiceCleanupCompletion, ManagedServiceCompletion, ManagedServiceConfig,
    ManagedServiceControlError, ManagedServiceDrain, ManagedServiceExit, ManagedServiceHealth,
    ManagedServiceLaunchError, ManagedServiceOutcome, ManagedServicePhase, ManagedServiceReadiness,
    ManagedServiceRefusal, ManagedServiceStatus, ManagedServiceStop, ManagedServiceWaitError,
};
