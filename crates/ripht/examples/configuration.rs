//! Resolve Ripht configuration for an application directory and print the winning values.
//!
//! Run from the workspace root (optionally passing an application root directory):
//! `cargo run -p ripht --example configuration`
//! `cargo run -p ripht --example configuration -- crates/ripht/examples/project`

use std::error::Error;
use std::ffi::OsString;

use ripht::config::{ConfigBuilder, ConfigKey};

fn main() -> Result<(), Box<dyn Error>> {
    let invocation_dir = std::env::current_dir()?;
    let app_root = std::env::args_os()
        .nth(1)
        .unwrap_or_else(|| OsString::from("."));
    let config = ConfigBuilder::new(app_root, invocation_dir)
        .environment(std::env::vars_os())
        .build()?;

    println!("public: {}", config.public_root().display());
    println!("front controller: {}", config.front_controller().display());
    println!("workers: {}", config.workers());
    println!(
        "public source: {:?}",
        config.origin(ConfigKey::PublicRoot).winner().source
    );
    Ok(())
}
