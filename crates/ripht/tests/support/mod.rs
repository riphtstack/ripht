//! Helpers shared by the `ripht` integration tests.
//!
//! Every test binary that declares `mod support;` compiles this module and
//! uses a different part of it.
#![allow(dead_code, reason = "each test binary uses a different subset")]

#[cfg(feature = "extension")]
use ripht::extension::{Extension, ExtensionError, ExtensionName, ExtensionSet};

#[cfg(feature = "serve")]
pub mod serve_fixture;

/// Builds an extension name that the test knows is valid.
#[cfg(feature = "extension")]
pub fn name(text: &str) -> ExtensionName {
    ExtensionName::new(text).expect("test names are valid")
}

/// Adds `extensions` to one set, in the order given.
#[cfg(feature = "extension")]
pub fn set_of<E: Extension>(extensions: impl IntoIterator<Item = E>) -> ExtensionSet {
    extensions
        .into_iter()
        .fold(ExtensionSet::default(), |set, extension| set.add(extension))
}

/// Builds `set` and returns the error that refuses it.
#[cfg(feature = "extension")]
pub fn refusal_of(set: ExtensionSet) -> ExtensionError {
    set.build().expect_err("the extension set is refused")
}
