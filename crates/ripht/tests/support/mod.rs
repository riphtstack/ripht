//! Helpers shared by the `ripht` integration tests.
//!
//! Every test binary that declares `mod support;` compiles this module and
//! uses a different part of it.
#![allow(dead_code, reason = "each test binary uses a different subset")]

#[cfg(feature = "extension")]
use std::error::Error;
#[cfg(feature = "extension")]
use std::sync::{Arc, Mutex};

#[cfg(feature = "extension")]
use ripht::extension::{
    Capability, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName,
    ExtensionRegistry, ExtensionSet,
};

#[cfg(feature = "serve")]
pub mod serve_fixture;

/// Builds an extension name that the test knows is valid.
#[cfg(feature = "extension")]
pub fn name(text: &str) -> ExtensionName {
    ExtensionName::new(text).expect("test names are valid")
}

/// Returns the code of the extension error wrapped inside `error`.
#[cfg(feature = "extension")]
pub fn inner_code(error: &ExtensionError) -> Option<&'static str> {
    error
        .source()
        .and_then(|source| source.downcast_ref::<ExtensionError>())
        .map(ExtensionError::code)
}

/// Adds `extensions` to one set, in the order given.
#[cfg(feature = "extension")]
pub fn set_of<E: EngineExtension>(extensions: impl IntoIterator<Item = E>) -> ExtensionSet {
    extensions
        .into_iter()
        .fold(ExtensionSet::default(), |set, extension| {
            set.extension(extension)
        })
}

/// Builds `set` and returns the error that refuses it.
#[cfg(feature = "extension")]
pub fn refusal_of(set: ExtensionSet) -> ExtensionError {
    set.build().expect_err("the extension set is refused")
}

/// What one extension saw of its registry while `register` ran.
#[cfg(feature = "extension")]
#[derive(Debug)]
pub struct Observation {
    /// The name the registry reported for the registering extension.
    pub extension: ExtensionName,
    /// The capabilities the registry listed as declared.
    pub declared: Vec<Capability>,
    /// The `Debug` text of the registry itself.
    pub registry_debug: String,
    /// The `Debug` text of the host handle, taken only when `Host` was declared.
    #[cfg(feature = "serve")]
    pub host_debug: Option<String>,
    /// The `Debug` text of the native handle, taken only when `PhpNative` was
    /// declared.
    #[cfg(feature = "native-functions")]
    pub php_debug: Option<String>,
    /// The `Debug` text of the duplex handle, taken only when `Duplex` was
    /// declared.
    #[cfg(all(
        feature = "native-functions",
        any(target_os = "linux", target_os = "macos")
    ))]
    pub duplex_debug: Option<String>,
}

#[cfg(feature = "extension")]
struct Inspector {
    descriptor: ExtensionDescriptor,
    seen: Arc<Mutex<Option<Observation>>>,
}

#[cfg(feature = "extension")]
impl EngineExtension for Inspector {
    fn descriptor(&self) -> ExtensionDescriptor {
        self.descriptor.clone()
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        let declared: Vec<Capability> = registry.declared().iter().collect();
        let registry_debug = format!("{registry:?}");
        let extension = registry.extension().clone();

        #[cfg(feature = "serve")]
        let host_debug = if declared.contains(&Capability::Host) {
            Some(format!("{:?}", registry.host()?))
        } else {
            None
        };

        #[cfg(feature = "native-functions")]
        let php_debug = if declared.contains(&Capability::PhpNative) {
            Some(format!("{:?}", registry.php()?))
        } else {
            None
        };

        #[cfg(all(
            feature = "native-functions",
            any(target_os = "linux", target_os = "macos")
        ))]
        let duplex_debug = if declared.contains(&Capability::Duplex) {
            Some(format!("{:?}", registry.duplex()?))
        } else {
            None
        };

        let earlier = self
            .seen
            .lock()
            .expect("the observation lock")
            .replace(Observation {
                extension,
                declared,
                registry_debug,
                #[cfg(feature = "serve")]
                host_debug,
                #[cfg(feature = "native-functions")]
                php_debug,
                #[cfg(all(
                    feature = "native-functions",
                    any(target_os = "linux", target_os = "macos")
                ))]
                duplex_debug,
            });

        assert!(earlier.is_none(), "the extension registers once");

        Ok(())
    }
}

/// Registers one extension with `descriptor` and returns what its registry and
/// capability handles showed it.
#[cfg(feature = "extension")]
pub fn inspect(descriptor: ExtensionDescriptor) -> Observation {
    let seen = Arc::new(Mutex::new(None));
    let inspector = Inspector {
        descriptor,
        seen: Arc::clone(&seen),
    };

    ExtensionSet::default()
        .extension(inspector)
        .build()
        .expect("the extension registers");

    let observation = seen.lock().expect("the observation lock").take();

    observation.expect("the extension registered")
}
