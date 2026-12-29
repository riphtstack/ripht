//! Registers the `"console"` duplex endpoint inside `ripht`.
//!
//! When a PHP script running under `ripht run` opens the `"console"` duplex
//! endpoint, Ripht connects it to [`ripht_console::session::serve`]
//! to render interactive terminal UI and prompts.
//!
//! In processes that never run PHP (such as the `ripht serve` host) the
//! endpoint sits unused, and inside HTTP worker processes `stdin` is not a TTY
//! so the handler returns `terminal_unavailable` without touching the terminal.

use ripht::advanced::extension::DuplexSocket;
use ripht::extension::{
    Capability, Extension, ExtensionDescriptor, ExtensionError, ExtensionName, ExtensionRegistry,
    ExtensionVersion,
};

/// The endpoint PHP opens with `ripht_duplex_open('console')`.
const ENDPOINT: &str = "console";

/// Engine extension that attaches [`ripht_console::session::serve`]
/// to the `"console"` duplex endpoint.
pub(crate) struct ConsoleEndpoint;

impl Extension for ConsoleEndpoint {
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
            .register(ENDPOINT, |socket: DuplexSocket| {
                // A socket that cannot be made a blocking stream is dropped, so PHP reads
                // end-of-file, as it does when the session's own socket setup fails.
                if let Ok(stream) = socket.into_std() {
                    #[cfg(unix)]
                    crate::terminal_signals::serve_console(stream.into());
                    #[cfg(windows)]
                    ripht_console::session::serve(stream.into());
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
            .add(RuntimeFloorExtension)
            .add(ConsoleEndpoint)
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
            .add(ConsoleEndpoint)
            .build()
            .expect_err("without the floor there is no duplex to open");

        assert_eq!(error.code(), "extension_missing_dependency");
    }
}
