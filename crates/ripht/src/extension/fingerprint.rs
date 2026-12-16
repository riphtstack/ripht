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

/// Returns the fingerprint of the extensions `registered` links into a worker.
///
/// Each extension that declares [`Capability::PhpNative`],
/// [`Capability::Duplex`], [`Capability::Offload`], or [`Capability::HostCall`]
/// is rendered as
/// `name@major.minor.patch`; the entries are sorted by name and joined with `;`.
/// The string is empty when no extension declares any of them. An extension that declares only
/// [`Capability::Host`] is not listed, because a worker does not run it.
///
/// Use this when your application owns its worker or its host. On the worker,
/// pass the string to `PhpWorker::extension_fingerprint`, which announces it in
/// the handshake. On the host, pass the string built from the same extensions to
/// `WorkerCommand::extension_fingerprint`, which refuses a worker whose
/// announcement differs. `run_application_worker_with` and
/// `ServeBuilder::extensions` do both for the standard worker and host.
///
/// Treat the string as opaque and compare it byte for byte. Any entry a later
/// release adds to it must be applied on both sides, so build it with this
/// function rather than by hand.
#[must_use]
pub fn worker_fingerprint(registered: &RegisteredExtensions) -> String {
    render(&registered.linked_natives())
}
