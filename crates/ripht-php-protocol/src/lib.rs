#![warn(missing_docs)]

//! Dependency-light wire contract shared by Ripht hosts and PHP workers.
//!
//! This crate owns only versioned data and byte framing. It does not execute
//! PHP, spawn workers, serve HTTP, or choose host policy.

mod frame;
mod host_call;
mod host_request;
mod request;

pub use frame::*;
pub use host_call::*;
pub use host_request::*;
pub use request::*;
