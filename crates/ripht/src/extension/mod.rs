//! Statically linked Rust extensions with declared capabilities.
//!
//! An [`EngineExtension`] is Rust code linked into an application binary. It
//! declares what it is and which capabilities it needs, then registers those
//! capabilities through a restricted [`ExtensionRegistry`]. It never receives
//! the engine, the supervisor, or a process handle. It runs in the process
//! that links it, with that process's privileges.
//!
//! The word "extension" also names PHP extensions compiled into the PHP
//! runtime (see `ripht::runtime::ExtensionInputs` with the `runtime`
//! feature). Those are a different mechanism.
//!
//! ```text
//! ExtensionSet::default().extension(a).extension(b).build()
//!         |
//!         +-- validates the whole graph before anything registers
//!         +-- registers in dependency order, lowest name first among
//!         |   extensions that are ready at the same time
//!         v
//!    RegisteredExtensions
//! ```
//!
//! Registration cannot cross a process boundary as code. A host that serves
//! PHP and the worker it launches are separate processes, so both binaries
//! build the same [`RegisteredExtensions`] from one function and each side
//! consumes only its own capabilities. The registry handles and the functions
//! that hand registrations to a worker or a `ServerBuilder` you own are in
//! `ripht::advanced::extension`.
//!
//! A host also checks that its worker links the same worker-side extensions
//! it was configured with: the two sides compare a fingerprint of the
//! [`Capability::PhpNative`], [`Capability::Duplex`], and [`Capability::Offload`]
//! extensions during the worker handshake, and a difference in either direction
//! stops startup.

mod descriptor;
mod error;
mod set;

#[cfg(all(
    feature = "native-functions",
    any(target_os = "linux", target_os = "macos")
))]
pub(crate) mod duplex;
pub(crate) mod fingerprint;
#[cfg(all(
    feature = "native-functions",
    any(target_os = "linux", target_os = "macos")
))]
pub(crate) mod floor;
#[cfg(feature = "serve")]
pub(crate) mod host;
#[cfg(all(feature = "serve", feature = "native-functions"))]
pub(crate) mod host_control;
#[cfg(all(
    feature = "native-functions",
    any(target_os = "linux", target_os = "macos")
))]
pub(crate) mod offload;
#[cfg(feature = "native-functions")]
pub(crate) mod php;

pub use descriptor::{
    Capability, CapabilitySet, ExtensionDescriptor, ExtensionName, ExtensionRequirement,
    ExtensionVersion, REGISTRY_API,
};
pub use error::ExtensionError;
pub use set::{EngineExtension, ExtensionRegistry, ExtensionSet, RegisteredExtensions};
