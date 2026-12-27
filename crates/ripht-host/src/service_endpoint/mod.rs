//! Local loopback RPC channel that lets a managed child process report
//! readiness, health, and shutdown progress back to its supervisor.
//!
//! When a host supervises a child process with [`crate::managed_service::ManagedService`],
//! the child often needs to say "I finished booting", "startup failed because
//! port 8080 is in use", or "I saw your drain request and I am shutting down".
//! This module sets up a private, token-authenticated localhost TCP endpoint
//! for a single service generation:
//!
//! - **Supervisor side**: call [`Endpoint::reserve`] before spawning the child,
//!   pass the resulting [`Credentials`] into the child's environment with
//!   [`Credentials::apply_to_launch`], launch the
//!   [`crate::managed_service::ManagedService`], and hand its controller to
//!   [`EndpointReservation::start`].
//! - **Child side**: call [`Credentials::consume_environment`] during
//!   single-threaded startup, then attach with [`Client::attach`] to send
//!   lifecycle updates or use [`Observer::wait_for_change`] to block until the
//!   supervisor's phase changes (such as entering [`Phase::Draining`]).
//!
//! Every connection must present a 32-byte random token preface before any
//! length prefix or JSON frame is read, and all frames are capped at 16 KiB.
//! The child never receives process-killing power over this channel; the
//! [`crate::managed_service::ManagedService`] task remains the sole owner of
//! process signals and cleanup.
//!
//! # Example
//!
//! ```rust,no_run
//! use std::num::NonZeroU64;
//! use ripht_host::managed_service::{ManagedService, ManagedServiceConfig};
//! use ripht_host::process::ProcessLaunchSpec;
//! use ripht_host::service_endpoint::{Endpoint, EndpointConfig};
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let generation = NonZeroU64::new(1).unwrap();
//! let reservation = Endpoint::reserve(generation, EndpointConfig::default()).await?;
//!
//! let launch = reservation
//!     .credentials()
//!     .apply_to_launch(ProcessLaunchSpec::new("/path/to/service"));
//! let service = ManagedService::launch(ManagedServiceConfig::new(launch, generation)).await?;
//! let endpoint = reservation.start(service.controller.clone())?;
//!
//! // ... supervise the service ...
//! endpoint.shutdown().await;
//! # Ok(())
//! # }
//! ```

mod client;
mod protocol;
mod server;

pub use client::{
    Client, ClientError, Credentials, ENDPOINT_ADDRESS_ENV, ENDPOINT_GENERATION_ENV,
    ENDPOINT_TOKEN_ENV, Observer,
};
pub use protocol::{Health, Outcome, Phase, Readiness, Snapshot};
pub use server::{
    Endpoint, EndpointActivity, EndpointCommandActivity, EndpointConfig, EndpointError,
    EndpointReservation,
};
