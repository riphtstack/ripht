//! Boots a generic application from an application bundle.
//!
//! The application is written to a directory, packed with `ripht-build`,
//! extracted by an `ApplicationCache`, and served from the extracted root
//! after the source directory is deleted, so the response can only come from
//! the bundle. The worker's `extension_dir` is the runtime bundle's
//! `lib/php/extensions` unless a `php.ini` sets one.
//!
//! The application cache extracts bundles on Unix only.

#[cfg(unix)]
mod support;

#[cfg(unix)]
#[path = "application_bundle_serve/unix.rs"]
mod unix;

#[cfg(unix)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    unix::main()
}

#[cfg(not(unix))]
fn main() {}
