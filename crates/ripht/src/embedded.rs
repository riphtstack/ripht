//! A PHP application carried inside the executable: a build script packs it,
//! and the executable unpacks it on its first start.

use ripht_build::ApplicationBundleLimits;

/// The largest application a build script packs and an executable unpacks.
const LIMITS: ApplicationBundleLimits = ApplicationBundleLimits {
    max_entries: 100_000,
    max_depth: 32,
    max_file_bytes: 256 * 1024 * 1024,
    max_total_bytes: 2 * 1024 * 1024 * 1024,
};

#[cfg(feature = "build")]
mod pack;
#[cfg(feature = "build")]
pub use pack::embed_app;

#[cfg(all(feature = "app", feature = "run", feature = "runtime-bundle"))]
mod unpack;
#[cfg(all(feature = "app", feature = "run", feature = "runtime-bundle"))]
pub use unpack::{EmbeddedApp, EmbeddedAppError};
