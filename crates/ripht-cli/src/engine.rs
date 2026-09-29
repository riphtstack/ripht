//! The extension set the `ripht` binary enters its engine process with.
//!
//! This is the one place the binary's engine extensions are listed. `main`
//! enters [`EngineProcess`](ripht::advanced::extension::EngineProcess) with it
//! before anything else, so a process spawned by `ripht_process_run` boots from
//! the same set its parent registered.

use ripht::advanced::extension::RuntimeFloorExtension;
use ripht::extension::{ExtensionError, ExtensionSet, RegisteredExtensions};

/// Builds the engine extensions: the PHP-runtime floor.
pub(crate) fn engine_extensions() -> Result<RegisteredExtensions, ExtensionError> {
    let set = ExtensionSet::default().extension(RuntimeFloorExtension);
    // Stage 4 of the console lane adds its one endpoint line here.

    set.build()
}
