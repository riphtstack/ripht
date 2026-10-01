//! The `"signals"` endpoint with a registration delay, contributed by
//! [`DelayedSignalEndpoint`].
//!
//! Test policy only: its handler sleeps for the delay, then runs the floor's own
//! `"signals"` handler. A subscription is acknowledged only after that sleep, so a
//! test can hold the acknowledgement back past the moment PHP opens the endpoint,
//! whatever the thread timing, and prove what PHP does before it arrives.

use std::sync::OnceLock;
use std::thread;
use std::time::Duration;

use ripht::advanced::extension::{DuplexSocket, signal_subscriber};
use ripht::extension::{
    Capability, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName,
    ExtensionRegistry, ExtensionVersion,
};

/// The name PHP opens, the same as the floor's endpoint.
const ENDPOINT: &str = "signals";

/// How long each subscription sleeps before registering. Process-global because a
/// duplex handler is a plain `fn`; set once, before the engine process is entered.
static DELAY: OnceLock<Duration> = OnceLock::new();

/// Registers `"signals"` in place of `SignalEndpoint`, with every subscription
/// delayed. It requires the runtime floor, which is what lets PHP open it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DelayedSignalEndpoint;

impl DelayedSignalEndpoint {
    /// The endpoint, with every subscription delayed by `delay`. Refuses a second
    /// delay in the same process.
    pub(crate) fn new(delay: Duration) -> Result<Self, String> {
        DELAY
            .set(delay)
            .map_err(|_| "the signals subscribe delay is already set".to_string())?;

        Ok(Self)
    }
}

impl EngineExtension for DelayedSignalEndpoint {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(
            ExtensionName::new("ripht-test-delayed-signals").expect("the extension name is valid"),
            ExtensionVersion::new(1, 0, 0),
        )
        .declares(Capability::Duplex)
        .requires(
            ExtensionName::new("ripht-runtime-floor").expect("the floor's name is valid"),
            ExtensionVersion::new(1, 0, 0),
        )
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        registry.duplex()?.endpoint(ENDPOINT, delayed_subscriber)
    }
}

fn delayed_subscriber(socket: DuplexSocket) {
    thread::sleep(DELAY.get().copied().unwrap_or_default());

    signal_subscriber(socket);
}
