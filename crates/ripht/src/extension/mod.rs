//! Rust extensions that add HTTP routes, shared host calls, background jobs,
//! byte channels, and native PHP functions to a Ripht server.
//!
//! Unlike PHP C extensions compiled into the PHP runtime (see
//! `ripht::runtime::ExtensionInputs`), a Ripht [`EngineExtension`] is Rust code
//! statically linked into your server binary. Each extension declares its name,
//! version, dependencies, and which [`Capability`] categories it needs, then
//! registers them through a scoped [`ExtensionRegistry`].
//!
//! # Capabilities at a glance
//!
//! | Capability | Runs in | What it adds | Feature |
//! |---|---|---|---|
//! | [`Capability::Host`] | HTTP server | Axum routes mounted under a URL prefix beside PHP | `serve` |
//! | [`Capability::HostCall`] | HTTP server (Tokio) | Async Rust handlers called from PHP via `Ripht\Host\Native\call`, with shared server state (pools, caches, counters, secrets) | `serve` + `native-functions` |
//! | [`Capability::PhpNative`] | PHP worker | Native PHP functions registered before the engine starts | `native-functions` |
//! | [`Capability::Offload`] | PHP worker thread pool | Named Rust CPU/blocking jobs called from PHP (`ripht_offload_call`) | `native-functions` |
//! | [`Capability::Duplex`] | PHP worker thread | Named bidirectional byte channels between PHP and Rust (`ripht_duplex_open`) | `native-functions` |
//!
//! # Why `App::extensions` takes a closure (`|| ...`)
//!
//! The HTTP server and its PHP workers are separate OS processes. Rust closures
//! and routers cannot cross process boundaries, so `App::extensions` accepts a
//! factory closure that runs once in the server process and once in the worker
//! startup path:
//!
//! - The server consumes host-side registrations (`Host` routes and `HostCall`
//!   handlers).
//! - Each worker consumes worker-side registrations (`PhpNative` functions,
//!   `Offload` jobs, and `Duplex` endpoints).
//! - During startup handshake, the server compares a fingerprint of every
//!   worker-side extension (`PhpNative`, `Duplex`, `Offload`, `HostCall`)
//!   between itself and each worker and refuses startup on any mismatch.
//!
//! Keep the closure deterministic, synchronous, and free of stdout output or
//! thread spawning (it runs before Tokio and before `App::env_vars` apply).
//!
//! # Validating and building an extension set
//!
//! [`ExtensionSet::build`] validates every descriptor, checks dependency
//! versions and cycles, and registers extensions in deterministic dependency
//! order (lowest name first among peers):
//!
//! ```
//! use ripht::extension::{
//!     EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName,
//!     ExtensionRegistry, ExtensionSet, ExtensionVersion,
//! };
//!
//! struct Marker;
//!
//! impl EngineExtension for Marker {
//!     fn descriptor(&self) -> ExtensionDescriptor {
//!         let name = ExtensionName::new("marker").expect("valid extension name");
//!         ExtensionDescriptor::new(name, ExtensionVersion::new(1, 0, 0))
//!     }
//!
//!     fn register(&self, _registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
//!         Ok(())
//!     }
//! }
//!
//! let registered = ExtensionSet::default().extension(Marker).build()?;
//! assert_eq!(registered.descriptors().len(), 1);
//! assert_eq!(registered.descriptors()[0].name().as_str(), "marker");
//! # Ok::<(), ExtensionError>(())
//! ```
//!
//! Lower-level registry handles (`HostRegistry`, `HostCallRegistry`,
//! `PhpRegistry`, `OffloadRegistry`, `DuplexRegistry`) and built-in extensions
//! (`RuntimeFloorExtension`, `HostControlExtension`, `HeldStreamsExtension`)
//! are re-exported from `ripht::advanced::extension`.

mod descriptor;
mod error;
mod set;

#[cfg(feature = "native-functions")]
pub(crate) mod duplex;
pub(crate) mod fingerprint;
#[cfg(feature = "native-functions")]
pub(crate) mod floor;
#[cfg(all(feature = "serve", feature = "native-functions"))]
pub(crate) mod held_streams;
#[cfg(feature = "serve")]
pub(crate) mod host;
#[cfg(feature = "serve")]
pub(crate) mod host_call;
#[cfg(all(feature = "serve", feature = "native-functions"))]
pub(crate) mod host_control;
#[cfg(feature = "native-functions")]
pub(crate) mod offload;
#[cfg(feature = "native-functions")]
pub(crate) mod php;

pub use descriptor::{
    Capability, CapabilitySet, ExtensionDescriptor, ExtensionName, ExtensionRequirement,
    ExtensionVersion, REGISTRY_API,
};
pub use error::ExtensionError;
pub use set::{EngineExtension, ExtensionRegistry, ExtensionSet, RegisteredExtensions};
