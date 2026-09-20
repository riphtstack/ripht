//! Helpers shared by the `ripht` integration tests.
//!
//! Every test binary that declares `mod support;` compiles this module and
//! uses a different part of it.
#![allow(dead_code, reason = "each test binary uses a different subset")]

#[cfg(feature = "extension")]
use std::error::Error;

#[cfg(feature = "extension")]
use ripht::extension::{ExtensionError, ExtensionName};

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
