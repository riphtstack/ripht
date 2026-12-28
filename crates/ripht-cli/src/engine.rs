//! Engine extensions registered by the `ripht` CLI binary.
//!
//! `main` passes [`engine_extensions`] into
//! [`EngineProcess::enter`](ripht::advanced::extension::EngineProcess::enter)
//! at startup so both the main process and any child spawned by
//! `ripht_process_run` share the exact same extension set and fingerprint.

use ripht::advanced::extension::RuntimeFloorExtension;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use ripht::advanced::extension::SignalEndpointExtension;
use ripht::extension::{ExtensionError, ExtensionSet, RegisteredExtensions};

/// Builds the CLI's registered extension set: [`RuntimeFloorExtension`], plus
/// `SignalEndpointExtension` on macOS/Linux and `ConsoleEndpoint` when the `console`
/// feature is enabled.
pub(crate) fn engine_extensions() -> Result<RegisteredExtensions, ExtensionError> {
    let set = ExtensionSet::new().add(RuntimeFloorExtension);
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let set = set.add(SignalEndpointExtension);
    #[cfg(feature = "console")]
    let set = set.add(crate::console::ConsoleEndpoint);

    set.build()
}
