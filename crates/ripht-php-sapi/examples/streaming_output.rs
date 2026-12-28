//! Streams PHP output chunk-by-chunk using `execute_streaming`.
//!
//! This is the direct streaming path. (`StreamingCallback` + hooks exists
//! too, but its closure runs once with the full buffered output — prefer
//! this API when you want real chunks.)
//!
//! Run: `cargo run --example streaming_output`

use std::path::PathBuf;

use ripht_php_sapi::{Engine, WebRequest};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let script_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts")
        .join("streaming.php");

    let exec = WebRequest::get().build(&script_path)?;

    println!("Executing PHP script with streaming output...\n");

    let result = Engine::execute_streaming(exec, |chunk| {
        print!("{}", String::from_utf8_lossy(chunk));
        std::io::Write::flush(&mut std::io::stdout()).ok();
    })?;

    if !result.is_success() {
        return Err(format!("status {}", result.status()).into());
    }

    Ok(())
}
