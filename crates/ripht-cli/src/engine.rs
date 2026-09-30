//! The extension set the `ripht` binary enters its engine process with.
//!
//! This is the one place the binary's engine extensions are listed. `main`
//! enters [`EngineProcess`](ripht::advanced::extension::EngineProcess) with it
//! before anything else, so a process spawned by `ripht_process_run` boots from
//! the same set its parent registered.

use ripht::advanced::extension::RuntimeFloorExtension;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use ripht::advanced::extension::SignalEndpoint;
use ripht::extension::{ExtensionError, ExtensionSet, RegisteredExtensions};

/// Builds the engine extensions: the PHP-runtime floor and, on macOS and Linux,
/// its `"signals"` endpoint, plus the `"console"` endpoint when the `console`
/// feature is on. Elsewhere the set is the floor alone.
pub(crate) fn engine_extensions() -> Result<RegisteredExtensions, ExtensionError> {
    let set = ExtensionSet::default().extension(RuntimeFloorExtension);
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let set = set.extension(SignalEndpoint);
    #[cfg(all(feature = "console", any(target_os = "macos", target_os = "linux")))]
    let set = set.extension(crate::console::ConsoleEndpoint);

    set.build()
}
