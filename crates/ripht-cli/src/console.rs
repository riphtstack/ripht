//! The `"console"` duplex endpoint, contributed to the engine by `ripht` itself.
//!
//! A plain PHP script under `ripht run` has no host of its own to register an endpoint, so the binary
//! registers the console's: opening `"console"` from PHP runs [`ripht_console::session::console_session`]
//! on the far end of the duplex, which owns the terminal for the session. The endpoint is inert in any
//! process that never starts PHP (the `ripht serve` host), and a serve worker never reaches a terminal:
//! its fd 0 is the request pipe, so the handler refuses `terminal_unavailable` before touching anything.
//!
//! Any other embedder registers the console exactly the same way — this type is the whole integration.

use ripht::advanced::extension::DuplexSocket;
use ripht::extension::{
    Capability, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName,
    ExtensionRegistry, ExtensionVersion,
};

/// The endpoint name PHP opens: `Duplex::open($ctx, 'console', …)`.
const ENDPOINT: &str = "console";

/// Registers the console session handler as the `"console"` duplex endpoint.
pub(crate) struct ConsoleEndpoint;

impl EngineExtension for ConsoleEndpoint {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(
            name("ripht-console-endpoint"),
            ExtensionVersion::new(1, 0, 0),
        )
        .declares(Capability::Duplex)
        .requires(name("ripht-runtime-floor"), ExtensionVersion::new(1, 0, 0))
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        registry
            .duplex()?
            .endpoint(ENDPOINT, |socket: DuplexSocket| {
                // A socket that cannot be made a blocking stream is dropped, so PHP reads
                // end-of-file, as it does when the session's own socket setup fails.
                if let Ok(stream) = socket.into_std() {
                    ripht_console::session::console_session(stream);
                }
            })
    }
}

fn name(text: &str) -> ExtensionName {
    ExtensionName::new(text).expect("the console extension names are valid")
}

#[cfg(test)]
mod tests {
    use ripht::advanced::extension::{RuntimeFloorExtension, worker_fingerprint};
    use ripht::extension::ExtensionSet;

    use super::*;

    #[test]
    fn the_console_endpoint_registers_beside_the_runtime_floor() {
        let registered = ExtensionSet::default()
            .extension(RuntimeFloorExtension)
            .extension(ConsoleEndpoint)
            .build()
            .expect("the console endpoint registers on top of the floor");

        assert!(
            worker_fingerprint(&registered).contains("ripht-console-endpoint@1.0.0"),
            "the endpoint is part of what the worker runs"
        );
    }

    #[test]
    fn the_console_endpoint_requires_the_runtime_floor() {
        let error = ExtensionSet::default()
            .extension(ConsoleEndpoint)
            .build()
            .expect_err("without the floor there is no duplex to open");

        assert_eq!(error.code(), "extension.missing_dependency");
    }
}
