//! Per-request environment variables and INI overrides.
//!
//! `env` values reach the script through `getenv()`/`$_ENV`;
//! `ini` overrides apply for this request only and are restored
//! afterwards. Startup-consumed settings (`output_buffering`,
//! `variables_order`, ...) can't change per request — set those via
//! `SapiConfig` (see `config_and_ini.rs`).
//!
//! Run: `cargo run --example env_and_ini`

use std::path::PathBuf;

use ripht_php_sapi::{Engine, WebRequest};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let script_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts")
        .join("env_and_ini.php");

    let exec = WebRequest::get()
        .env("FOO", "bar")
        .env("HELLO", "world")
        .ini("display_errors", "1")
        .ini("memory_limit", "64M")
        .build(&script_path)?;

    let result = Engine::execute(exec)?;

    println!("Status: {}", result.status());
    println!("{}", result.text());

    Ok(())
}
