//! Engine configuration with `SapiConfig`: SAPI identity, startup INI, and
//! how it differs from per-request overrides.
//!
//! `SapiConfig` applies once, before the first `RiphtSapi::instance()` —
//! it owns startup-consumed settings (`output_buffering`,
//! `variables_order`, ...) that per-request `.with_ini()` overrides cannot
//! change. Per-request overrides suit runtime-read settings and are
//! restored after each request.
//!
//! Run: `cargo run --example config_and_ini`

use std::path::PathBuf;

use ripht_php_sapi::{RiphtSapi, SapiConfig, WebRequest};

fn script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/config_probe.php")
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Configure BEFORE the first instance() — this is engine startup state.
    RiphtSapi::configure(
        SapiConfig::new()
            .sapi_name("config-demo")
            .ini_entry("memory_limit", "192M")
            .ignore_php_ini(true),
    )?;

    let php = RiphtSapi::instance();

    // A per-request override rides along with one request only.
    let request = WebRequest::get()
        .with_ini("user_agent", "ripht-demo/1.0")
        .build(script())?;

    print!(
        "{}",
        php.execute(request)?
            .body_string()
    );

    // The next request runs without it — overrides are restored.
    let request = WebRequest::get().build(script())?;
    let body = php
        .execute(request)?
        .body_string();
    assert!(body.contains("per-request:   \n"), "override was restored");

    println!("config and ini ok");

    Ok(())
}
