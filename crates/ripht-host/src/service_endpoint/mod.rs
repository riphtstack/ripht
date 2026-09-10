//! Authenticated, bounded child coordination for one managed service.
//!
//! The endpoint validates a fixed token preface before reading a length or
//! parsing a frame. Typed requests carry no process-control authority; the
//! managed-service actor remains the sole lifecycle and exact-child owner.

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
