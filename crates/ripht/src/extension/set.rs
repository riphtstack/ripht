use std::collections::BTreeSet;
use std::fmt;

use super::descriptor::{
    Capability, CapabilitySet, ExtensionDescriptor, ExtensionName, REGISTRY_API,
};
#[cfg(feature = "native-functions")]
use super::duplex::DuplexRegistrations;
use super::error::ExtensionError;
#[cfg(feature = "native-functions")]
use super::floor::Floor;
#[cfg(all(unix, feature = "native-functions"))]
use super::floor::SignalSubscribers;
#[cfg(feature = "serve")]
use super::host::HostRegistrations;
#[cfg(feature = "serve")]
use super::host_call::HostCallRegistrations;
#[cfg(feature = "native-functions")]
use super::offload::OffloadRegistrations;
#[cfg(feature = "native-functions")]
use super::php::PhpRegistrations;

/// Statically linked Rust code that registers declared capabilities.
///
/// An extension runs in the process that links it, the host or the worker,
/// with that process's privileges. It is not isolated from the application
/// binary that links it.
pub trait EngineExtension: Send + Sync + 'static {
    /// Describes the extension. Called once while the set is built.
    fn descriptor(&self) -> ExtensionDescriptor;

    /// Registers the capabilities the descriptor declared.
    ///
    /// # Errors
    ///
    /// Returns an error to refuse registration; the whole build then fails.
    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError>;
}

impl<T: EngineExtension + ?Sized> EngineExtension for Box<T> {
    fn descriptor(&self) -> ExtensionDescriptor {
        (**self).descriptor()
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        (**self).register(registry)
    }
}

/// Capability handles offered to one extension while it registers.
///
/// Only capabilities the extension declared are available. Each handle borrows
/// the registry mutably, so an extension takes them one at a time.
pub struct ExtensionRegistry<'registration> {
    extension: &'registration ExtensionName,
    declared: &'registration CapabilitySet,
    #[cfg_attr(
        not(any(feature = "serve", feature = "native-functions")),
        allow(dead_code)
    )]
    registrations: &'registration mut Registrations,
}

impl fmt::Debug for ExtensionRegistry<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ExtensionRegistry")
            .field("extension", &self.extension)
            .field("declared", &self.declared)
            .finish_non_exhaustive()
    }
}

impl ExtensionRegistry<'_> {
    /// Returns the extension that is registering.
    #[must_use]
    pub fn extension(&self) -> &ExtensionName {
        self.extension
    }

    /// Returns the capabilities the extension declared.
    #[must_use]
    pub fn declared(&self) -> &CapabilitySet {
        self.declared
    }

    /// Fails unless the extension declared `capability`.
    #[cfg(any(feature = "serve", feature = "native-functions"))]
    pub(super) fn require(&self, capability: Capability) -> Result<(), ExtensionError> {
        if self.declared.contains(capability) {
            return Ok(());
        }

        Err(ExtensionError::UndeclaredCapability {
            extension: self.extension.clone(),
            capability,
        })
    }
}

/// Everything the registered extensions contributed, per capability.
#[derive(Default)]
pub(super) struct Registrations {
    #[cfg(feature = "serve")]
    host: HostRegistrations,
    #[cfg(feature = "serve")]
    host_calls: HostCallRegistrations,
    #[cfg(feature = "native-functions")]
    php: PhpRegistrations,
    #[cfg(feature = "native-functions")]
    duplex: DuplexRegistrations,
    #[cfg(feature = "native-functions")]
    offload: OffloadRegistrations,
    /// The runtime floor's parts, handed over by the floor extension and taken by
    /// the engine entry.
    #[cfg(feature = "native-functions")]
    floor: Option<Floor>,
    #[cfg(all(unix, feature = "native-functions"))]
    signal_subscribers: Option<std::sync::Arc<SignalSubscribers>>,
}

#[cfg(feature = "serve")]
impl ExtensionRegistry<'_> {
    pub(super) fn host_parts(&mut self) -> (&ExtensionName, &mut HostRegistrations) {
        (self.extension, &mut self.registrations.host)
    }
}

#[cfg(feature = "serve")]
impl RegisteredExtensions {
    pub(super) fn host_registrations(&self) -> &HostRegistrations {
        &self.registrations.host
    }

    pub(super) fn host_call_registrations(&self) -> &HostCallRegistrations {
        &self.registrations.host_calls
    }
}

#[cfg(feature = "serve")]
impl ExtensionRegistry<'_> {
    pub(super) fn host_call_parts(&mut self) -> (&ExtensionName, &mut HostCallRegistrations) {
        (self.extension, &mut self.registrations.host_calls)
    }
}

#[cfg(feature = "native-functions")]
impl ExtensionRegistry<'_> {
    pub(super) fn php_parts(&mut self) -> (&ExtensionName, &mut PhpRegistrations) {
        (self.extension, &mut self.registrations.php)
    }
}

#[cfg(feature = "native-functions")]
impl RegisteredExtensions {
    pub(super) fn php_registrations(&self) -> &PhpRegistrations {
        &self.registrations.php
    }
}

#[cfg(feature = "native-functions")]
impl ExtensionRegistry<'_> {
    pub(super) fn duplex_parts(&mut self) -> (&ExtensionName, &mut DuplexRegistrations) {
        (self.extension, &mut self.registrations.duplex)
    }
}

#[cfg(feature = "native-functions")]
impl RegisteredExtensions {
    pub(super) fn duplex_registrations(&self) -> &DuplexRegistrations {
        &self.registrations.duplex
    }
}

#[cfg(feature = "native-functions")]
impl ExtensionRegistry<'_> {
    pub(super) fn offload_parts(&mut self) -> (&ExtensionName, &mut OffloadRegistrations) {
        (self.extension, &mut self.registrations.offload)
    }
}

#[cfg(feature = "native-functions")]
impl RegisteredExtensions {
    pub(super) fn offload_registrations(&self) -> &OffloadRegistrations {
        &self.registrations.offload
    }
}

#[cfg(feature = "native-functions")]
impl ExtensionRegistry<'_> {
    pub(super) fn hand_floor(&mut self, floor: Floor) {
        self.registrations.floor = Some(floor);
    }

    #[cfg(unix)]
    pub(super) fn hand_signal_subscribers(
        &mut self,
        subscribers: std::sync::Arc<SignalSubscribers>,
    ) {
        self.registrations.signal_subscribers = Some(subscribers);
    }
}

#[cfg(feature = "native-functions")]
impl RegisteredExtensions {
    #[cfg(feature = "serve")]
    pub(crate) fn has_floor(&self) -> bool {
        self.registrations.floor.is_some()
    }

    pub(super) fn take_floor(&mut self) -> Option<Floor> {
        self.registrations.floor.take()
    }

    #[cfg(unix)]
    pub(super) fn take_signal_subscribers(&mut self) -> Option<std::sync::Arc<SignalSubscribers>> {
        self.registrations.signal_subscribers.take()
    }
}

/// A validated set of extensions that already registered.
///
/// The value is immutable. Pass it to each entry point that consumes
/// registrations; each entry point uses only its own capability categories.
#[derive(Default)]
pub struct RegisteredExtensions {
    descriptors: Vec<ExtensionDescriptor>,
    #[cfg_attr(
        not(any(feature = "serve", feature = "native-functions")),
        allow(dead_code)
    )]
    registrations: Registrations,
}

impl fmt::Debug for RegisteredExtensions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RegisteredExtensions")
            .field("descriptors", &self.descriptors)
            .finish_non_exhaustive()
    }
}

impl RegisteredExtensions {
    /// Returns descriptors in registration order.
    ///
    /// Order is dependency order: an extension follows every extension it
    /// requires. Among extensions that are ready at the same time, the lowest
    /// name registers first.
    #[must_use]
    pub fn descriptors(&self) -> &[ExtensionDescriptor] {
        &self.descriptors
    }

    /// Reports whether no extension registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.descriptors.is_empty()
    }
}

/// A collection of extensions awaiting validation.
///
/// ```
/// use ripht::extension::{ExtensionSet, RegisteredExtensions};
///
/// let registered: RegisteredExtensions = ExtensionSet::default().build()?;
///
/// assert!(registered.is_empty());
/// # Ok::<(), ripht::extension::ExtensionError>(())
/// ```
#[derive(Default)]
pub struct ExtensionSet {
    extensions: Vec<Box<dyn EngineExtension>>,
}

impl fmt::Debug for ExtensionSet {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ExtensionSet")
            .field("extensions", &self.extensions.len())
            .finish()
    }
}

impl ExtensionSet {
    /// Adds one extension.
    #[must_use]
    pub fn extension(mut self, extension: impl EngineExtension) -> Self {
        self.extensions.push(Box::new(extension));

        self
    }

    /// Validates the whole graph, then registers every extension in order.
    ///
    /// No extension registers anything unless validation of every descriptor
    /// passes. Validation checks run over descriptors sorted by name, so the
    /// reported failure does not depend on the order extensions were added.
    ///
    /// # Errors
    ///
    /// Returns the first failure: a duplicate name, an incompatible registry
    /// API, a reserved or uncompiled capability, a missing or incompatible
    /// dependency, a dependency cycle, or an error returned by an extension.
    /// An error an extension returns keeps its own [`code`](ExtensionError::code)
    /// when it names the extension, and is wrapped in
    /// [`ExtensionError::RegistrationFailed`] when it does not.
    pub fn build(self) -> Result<RegisteredExtensions, ExtensionError> {
        let mut entries: Vec<Entry> = self
            .extensions
            .into_iter()
            .map(|extension| Entry {
                descriptor: extension.descriptor(),
                extension,
            })
            .collect();

        entries.sort_by(|left, right| left.descriptor.name().cmp(right.descriptor.name()));

        check_unique_names(&entries)?;

        for entry in &entries {
            check_descriptor(&entry.descriptor)?;
        }

        let providers = dependency_providers(&entries)?;

        check_versions(&entries, &providers)?;

        let order = registration_order(&entries, &providers)?;

        register_in_order(entries, &order)
    }
}

struct Entry {
    descriptor: ExtensionDescriptor,
    extension: Box<dyn EngineExtension>,
}

fn check_unique_names(entries: &[Entry]) -> Result<(), ExtensionError> {
    for pair in entries.windows(2) {
        if pair[0].descriptor.name() == pair[1].descriptor.name() {
            return Err(ExtensionError::DuplicateName {
                extension: pair[0].descriptor.name().clone(),
            });
        }
    }

    Ok(())
}

fn check_descriptor(descriptor: &ExtensionDescriptor) -> Result<(), ExtensionError> {
    if descriptor.registry_api() != REGISTRY_API {
        return Err(ExtensionError::IncompatibleRegistryApi {
            extension: descriptor.name().clone(),
            declared: descriptor.registry_api(),
            supported: REGISTRY_API,
        });
    }

    for capability in descriptor.capabilities().iter() {
        check_capability(descriptor.name(), capability)?;
    }

    Ok(())
}

fn check_capability(
    extension: &ExtensionName,
    capability: Capability,
) -> Result<(), ExtensionError> {
    let compiled = match capability {
        Capability::Host => cfg!(feature = "serve"),
        Capability::PhpNative => cfg!(feature = "native-functions"),
        Capability::Duplex => cfg!(feature = "native-functions"),
        Capability::Offload => cfg!(feature = "native-functions"),
        Capability::HostCall => cfg!(feature = "serve"),
        Capability::Commands | Capability::Build => {
            return Err(ExtensionError::UnsupportedCapability {
                extension: extension.clone(),
                capability,
            });
        }
    };

    if compiled {
        return Ok(());
    }

    Err(ExtensionError::CapabilityNotCompiled {
        extension: extension.clone(),
        capability,
    })
}

/// Resolves every requirement to the entry index that provides it.
///
/// `providers[index]` lists the entries `entries[index]` requires, in the order
/// it declared them. `entries` is sorted by name and free of duplicates, so a
/// binary search finds each provider.
fn dependency_providers(entries: &[Entry]) -> Result<Vec<Vec<usize>>, ExtensionError> {
    let mut providers = Vec::with_capacity(entries.len());

    for entry in entries {
        let mut entry_providers = Vec::with_capacity(entry.descriptor.requirements().len());

        for requirement in entry.descriptor.requirements() {
            let Ok(index) = entries
                .binary_search_by(|candidate| candidate.descriptor.name().cmp(&requirement.name))
            else {
                return Err(ExtensionError::MissingDependency {
                    extension: entry.descriptor.name().clone(),
                    requires: requirement.name.clone(),
                });
            };

            entry_providers.push(index);
        }

        providers.push(entry_providers);
    }

    Ok(providers)
}

/// Fails when a provider's version does not satisfy the requirement on it.
fn check_versions(entries: &[Entry], providers: &[Vec<usize>]) -> Result<(), ExtensionError> {
    for (entry, entry_providers) in entries.iter().zip(providers) {
        let requirements = entry.descriptor.requirements();

        for (requirement, &provider) in requirements.iter().zip(entry_providers) {
            let found = entries[provider].descriptor.version();

            if !found.satisfies(requirement.minimum) {
                return Err(ExtensionError::IncompatibleDependency {
                    extension: entry.descriptor.name().clone(),
                    requires: requirement.name.clone(),
                    minimum: requirement.minimum,
                    found,
                });
            }
        }
    }

    Ok(())
}

/// Orders entry indices so every provider precedes its dependents.
///
/// Ready entries are taken lowest index first, which is name order because
/// `entries` is sorted by name.
fn registration_order(
    entries: &[Entry],
    providers: &[Vec<usize>],
) -> Result<Vec<usize>, ExtensionError> {
    let mut unmet: Vec<usize> = providers.iter().map(Vec::len).collect();
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); entries.len()];

    for (dependent, entry_providers) in providers.iter().enumerate() {
        for &provider in entry_providers {
            dependents[provider].push(dependent);
        }
    }

    let mut ready: BTreeSet<usize> = unmet
        .iter()
        .enumerate()
        .filter(|(_, count)| **count == 0)
        .map(|(index, _)| index)
        .collect();
    let mut order = Vec::with_capacity(entries.len());

    while let Some(index) = ready.pop_first() {
        order.push(index);

        for &dependent in &dependents[index] {
            unmet[dependent] -= 1;

            if unmet[dependent] == 0 {
                ready.insert(dependent);
            }
        }
    }

    if order.len() == entries.len() {
        return Ok(order);
    }

    let mut placed = vec![false; entries.len()];

    for &index in &order {
        placed[index] = true;
    }

    Err(ExtensionError::DependencyCycle {
        path: cycle_path(entries, providers, &placed),
    })
}

/// Follows unplaced providers from the first unplaced entry until one repeats.
///
/// Every unplaced entry has at least one unplaced provider, so the walk always
/// closes on a cycle.
fn cycle_path(entries: &[Entry], providers: &[Vec<usize>], placed: &[bool]) -> Vec<ExtensionName> {
    let Some(start) = placed.iter().position(|placed| !placed) else {
        return Vec::new();
    };
    let mut walk = vec![start];

    loop {
        let current = walk[walk.len() - 1];
        let Some(next) = providers[current]
            .iter()
            .copied()
            .find(|provider| !placed[*provider])
        else {
            break;
        };
        let repeat = walk.iter().position(|visited| *visited == next);

        walk.push(next);

        if let Some(first) = repeat {
            walk.drain(..first);

            break;
        }
    }

    walk.iter()
        .map(|index| entries[*index].descriptor.name().clone())
        .collect()
}

fn register_in_order(
    entries: Vec<Entry>,
    order: &[usize],
) -> Result<RegisteredExtensions, ExtensionError> {
    let mut rank = vec![0; entries.len()];

    for (position, &index) in order.iter().enumerate() {
        rank[index] = position;
    }

    let mut ranked: Vec<(usize, Entry)> = entries.into_iter().enumerate().collect();

    ranked.sort_by_key(|(index, _)| rank[*index]);

    let mut registered = RegisteredExtensions {
        descriptors: Vec::with_capacity(ranked.len()),
        registrations: Registrations::default(),
    };

    for (_, entry) in ranked {
        registered.register(entry)?;
    }

    Ok(registered)
}

impl RegisteredExtensions {
    /// Registers `extension` after the extensions already here, as a set
    /// whose last extension it was would have.
    #[cfg(all(feature = "serve", feature = "native-functions"))]
    pub(crate) fn with_builtin(
        mut self,
        extension: impl EngineExtension,
    ) -> Result<Self, ExtensionError> {
        let descriptor = extension.descriptor();

        if self
            .descriptors
            .iter()
            .any(|registered| registered.name() == descriptor.name())
        {
            return Err(ExtensionError::DuplicateName {
                extension: descriptor.name().clone(),
            });
        }

        check_descriptor(&descriptor)?;
        self.register(Entry {
            descriptor,
            extension: Box::new(extension),
        })?;

        Ok(self)
    }

    fn register(&mut self, entry: Entry) -> Result<(), ExtensionError> {
        let mut registry = ExtensionRegistry {
            extension: entry.descriptor.name(),
            declared: entry.descriptor.capabilities(),
            registrations: &mut self.registrations,
        };

        // The first extension that declares host calls brings the one native
        // they all share, before it registers anything of its own.
        #[cfg(all(feature = "serve", feature = "native-functions"))]
        if entry
            .descriptor
            .capabilities()
            .contains(Capability::HostCall)
            && !self
                .descriptors
                .iter()
                .any(|registered| registered.capabilities().contains(Capability::HostCall))
        {
            registry
                .ripht_natives(&super::host_call::NATIVES)
                .map_err(|error| error.attributed_to(entry.descriptor.name()))?;
        }

        entry
            .extension
            .register(&mut registry)
            .map_err(|error| error.attributed_to(entry.descriptor.name()))?;

        self.descriptors.push(entry.descriptor);

        Ok(())
    }
}
