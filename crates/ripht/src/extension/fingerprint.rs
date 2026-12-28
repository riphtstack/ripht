use std::collections::BTreeSet;

use super::descriptor::{Capability, CapabilitySet, ExtensionName, ExtensionVersion};
use super::set::RegisteredExtensions;

/// Separates the entries of a worker fingerprint.
const ENTRY_SEPARATOR: &str = ";";

/// The extensions a worker links, as name and version pairs in name order.
///
/// A set, so the same pair added twice counts once, and ordered by name first,
/// so the rendered fingerprint is sorted by name however the pairs arrived.
pub(crate) type LinkedNatives = BTreeSet<(ExtensionName, ExtensionVersion)>;

impl RegisteredExtensions {
    /// Collects the extensions that declare [`Capability::PhpNative`],
    /// [`Capability::Duplex`], [`Capability::Offload`], or
    /// [`Capability::HostCall`].
    ///
    /// Only those must be linked into a worker: native functions run on its PHP
    /// threads, duplex endpoint handlers are spawned inside it when its PHP opens
    /// one, offload jobs run on its pool threads when its PHP calls one, and a
    /// host call's native, `Ripht\Host\Native\call`, registers in it. An
    /// extension that declares none of them, such as a `Host`-only one, changes
    /// nothing the worker runs.
    pub(crate) fn linked_natives(&self) -> LinkedNatives {
        self.descriptors()
            .iter()
            .filter(|descriptor| runs_in_the_worker(descriptor.capabilities()))
            .map(|descriptor| (descriptor.name().clone(), descriptor.version()))
            .collect()
    }
}

fn runs_in_the_worker(capabilities: &CapabilitySet) -> bool {
    capabilities.contains(Capability::PhpNative)
        || capabilities.contains(Capability::Duplex)
        || capabilities.contains(Capability::Offload)
        || capabilities.contains(Capability::HostCall)
}

/// Renders `natives` as `name@major.minor.patch` entries joined by `;`.
pub(crate) fn render(natives: &LinkedNatives) -> String {
    natives
        .iter()
        .map(|(name, version)| format!("{name}@{version}"))
        .collect::<Vec<_>>()
        .join(ENTRY_SEPARATOR)
}

/// Returns the handshake fingerprint of all worker-side extensions in `registered`.
///
/// Includes every extension declaring [`Capability::PhpNative`],
/// [`Capability::Duplex`], [`Capability::Offload`], or [`Capability::HostCall`]
/// formatted as `name@major.minor.patch`, sorted alphabetically and joined with
/// `;`. Returns an empty string when none declare those capabilities.
/// Extensions declaring only [`Capability::Host`] are omitted because workers
/// do not execute HTTP routes.
///
/// Use this when wiring a custom `PhpWorker` and `ServerBuilder` yourself: pass
/// the value to `PhpWorker::extension_fingerprint` in the worker and to
/// `WorkerCommand::extension_fingerprint` in the host so startup fails fast if
/// the two sides ever drift out of sync. `App::serve`, `App::pool`,
/// `PhpBuildServer::extensions`, and `run_application_worker_with` handle this
/// automatically.
///
/// Treat the returned string as opaque and always construct it with this
/// function on both sides rather than assembling it by hand.
#[must_use]
pub fn worker_fingerprint(registered: &RegisteredExtensions) -> String {
    render(&registered.linked_natives())
}
