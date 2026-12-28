//! Demonstrates how to enable and view `tracing` crate (`RUST_LOG`) logs from
//! the SAPI. For PHP function-call trees (`TracePatterns` and manual trace
//! sessions), see `function_tracing.rs`.
//!
//! To see logs, run with `RUST_LOG` set to a level (info, debug, trace):
//! `RUST_LOG=debug cargo run -p ripht-php-sapi --example sapi_tracing_logs --features tracing`

use std::path::PathBuf;

use ripht_php_sapi::{Engine, WebRequest};
use tracing::info;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 1. Initialize a tracing subscriber.
    // This is required to actually see any output. The `fmt` subscriber
    // reads the RUST_LOG environment variable.
    tracing_subscriber::fmt::init();

    let script_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts")
        .join("hello.php");

    info!("Executing request...");
    let exec = WebRequest::get().build(&script_path)?;

    // The SAPI will emit traces during execution based on the RUST_LOG level.
    // - INFO: Lifecycle milestones
    // - DEBUG: Request details and status
    // - TRACE: Internal plumbing and data flow
    let result = Engine::execute(exec)?;

    info!("Done. Status: {}", result.status());

    if !result.is_success() {
        return Err(format!("status {}", result.status()).into());
    }

    Ok(())
}
