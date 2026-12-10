//! Discover a Composer application without starting PHP.
//!
//! `cargo run -p ripht --example discover_app --no-default-features --features app --locked --offline`

use std::error::Error;
use std::path::Path;

use ripht::App;

fn main() -> Result<(), Box<dyn Error>> {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/project");
    let app = App::discover(fixture)?;
    let descriptor = app.descriptor();

    println!(
        "package={}",
        descriptor.composer().package().unwrap_or("<unnamed>")
    );
    if let Some(console) = descriptor.entrypoints().console() {
        println!("console={}", console.script().declared().display());
    }
    if let Some(web) = descriptor.entrypoints().web() {
        println!("public={}", web.public_root().declared().display());
    }

    Ok(())
}
