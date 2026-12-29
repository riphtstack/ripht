//! Supervise a single child service with graceful drain, forced-stop deadlines,
//! health and readiness tracking, and process-group cleanup whose result is
//! reported.
//!
//! Use this module when your host runs a long-lived child process (such as a
//! PHP queue supervisor, scheduler, or custom daemon) and needs a clean way to
//! track its lifecycle from startup through shutdown without polling timers.
//!
//! Calling [`Service::launch`] spawns the child inside its own Unix
//! session and starts a dedicated Tokio task that sleeps until a command
//! arrives, `SIGCHLD` fires, or a drain/kill deadline expires. It returns three
//! handles:
//!
//! - [`Service::control`] ([`Control`]): a cloneable
//!   handle for reporting readiness/health, reading captured output, or
//!   requesting graceful drain and stop.
//! - [`Service::status`]: a [`tokio::sync::watch::Receiver`] that
//!   publishes [`Status`] snapshots only when state actually
//!   changes.
//! - [`Service::completion`] ([`Wait`]): a future that
//!   resolves once the child and its process group have been reaped and cleaned
//!   up, returning a [`Completion`].
//!
//! The child's process group is killed when this program returns from `main`,
//! panics or calls [`std::process::exit`]. What a signal without a handler
//! leaves running depends on the system: see
//! [`crate::process::OwnedProcessRegistry`].
//!
//! To let the child process itself report readiness, health, or stop
//! acceptance back to this supervisor over an authenticated local socket, pair
//! [`Service`] with [`crate::service_endpoint::Endpoint`].
//!
//! # Example
//!
//! ```rust,no_run
//! use std::num::NonZeroU64;
//! use std::time::Duration;
//! use ripht_host::managed_service::{
//!     Service, Config, Stop,
//! };
//! use ripht_host::process::ProcessLaunchSpec;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let spec = ProcessLaunchSpec::new("/bin/sleep")
//!     .arguments(["30"])
//!     .capture_output(true);
//! let config = Config::new(spec, NonZeroU64::new(1).unwrap());
//!
//! let service = Service::launch(config).await?;
//! service.control.report_ready().await?;
//!
//! // Ask the child to stop gracefully, escalating to SIGKILL after 5 seconds.
//! service
//!     .control
//!     .request_stop(Stop::Graceful {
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
mod children;
mod failure_guard;
mod state;
mod types;

pub use actor::{Control, Service, Wait};
pub use failure_guard::{Cleanup, CleanupError, FailureGuard};
pub use types::{
    CleanupCompletion, Completion, Config, ControlError, Drain, Exit, Health, LaunchError, Outcome,
    Phase, Readiness, Refusal, Status, Stop, WaitError,
};
