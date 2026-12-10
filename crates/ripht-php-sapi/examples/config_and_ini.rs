//! Engine configuration with `SapiConfig`: SAPI identity, startup INI, and
//! how it differs from per-request overrides.
//!
//! `SapiConfig` applies once, before the first explicit start, executor
//! acquisition, or execution — it owns startup-consumed settings
//! (`output_buffering`, `variables_order`, ...) that per-request `.ini()`
//! overrides cannot change. Per-request overrides suit runtime-read settings
//! and are restored after each request.
//!
//! Run: `cargo run --example config_and_ini`

use std::path::PathBuf;

use ripht_php_sapi::{Engine, SapiConfig, WebRequest};

fn script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/config_probe.php")
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Configure before the first explicit start, executor acquisition, or
    // execution — this is engine startup state.
    Engine::configure(
        SapiConfig::new()
            .sapi_name("embed")
            .ini_entry("memory_limit", "192M")
            .ignore_php_ini(true),
    )?;

    // A per-request override rides along with one request only.
    let request = WebRequest::get()
        .ini("user_agent", "ripht-demo/1.0")
        .build(script())?;

    print!("{}", Engine::execute(request)?.text());

    // The next request runs without it — overrides are restored.
    let request = WebRequest::get().build(script())?;
    let body = Engine::execute(request)?.text();
    assert!(body.contains("per-request:   \n"), "override was restored");

    println!("config and ini ok");

    Ok(())
}
