//! Basic PHP script execution demonstrating simple GET request handling.
//!
//! Run: `cargo run --example basic_execution`

use std::path::PathBuf;

use ripht_php_sapi::{Engine, WebRequest};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let script_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts")
        .join("hello.php");

    let exec = WebRequest::get().build(&script_path)?;

    let result = Engine::execute(exec)?;

    println!("Body: {}", result.text());
    println!("Status: {}", result.status());

    for error in result.errors() {
        eprintln!("{}: {}", error.level, error.message);
    }

    if !result.is_success() || result.has_errors() {
        return Err("hello.php did not run cleanly".into());
    }

    Ok(())
}
