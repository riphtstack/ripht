//! Writes the files `include_app!` reads, so that the guides' blocks compile.

use std::path::PathBuf;

fn main() -> std::io::Result<()> {
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR"));

    for name in ["ripht-app.bundle", "ripht-app.id"] {
        std::fs::write(out_dir.join(name), "")?;
    }
    println!("cargo:rerun-if-changed=build.rs");
    Ok(())
}
