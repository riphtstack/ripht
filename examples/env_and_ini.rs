//! Per-request environment variables and INI overrides.
//!
//! `with_env` values reach the script through `getenv()`/`$_ENV`;
//! `with_ini` overrides apply for this request only and are restored
//! afterwards. Startup-consumed settings (`output_buffering`,
//! `variables_order`, ...) can't change per request — set those via
//! `SapiConfig` (see `config_and_ini.rs`).
//!
//! Run: `cargo run --example env_and_ini`

use std::path::PathBuf;

use ripht_php_sapi::{RiphtSapi, WebRequest};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let sapi = RiphtSapi::instance();

    let script_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts")
        .join("env_and_ini.php");

    let exec = WebRequest::get()
        .with_env("FOO", "bar")
        .with_env("HELLO", "world")
        .with_ini("display_errors", "1")
        .with_ini("memory_limit", "64M")
        .build(&script_path)?;

    let result = sapi.execute(exec)?;

    println!("Status: {}", result.status_code());
    println!("{}", result.body_string());

    Ok(())
}
