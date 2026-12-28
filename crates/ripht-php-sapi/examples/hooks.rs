//! [`ExecutionHooks`]: follow a request from start to finish, read the
//! messages PHP logged, and drop a response header.
//!
//! Run: `cargo run --example hooks`

use std::fs;
use std::path::Path;
use std::time::Instant;

use ripht_php_sapi::{
    Engine, ExecutionHooks, ExecutionMessage, ExecutionResult, WebRequest,
};

struct RequestLog {
    started: Instant,
}

impl ExecutionHooks for RequestLog {
    fn on_script_executing(&mut self, script_path: &Path) {
        println!("running {}", script_path.display());
    }

    fn on_php_message(&mut self, message: &ExecutionMessage) {
        println!("php {}: {}", message.level, message.message);
    }

    /// Returning `false` keeps the header out of the response.
    fn on_header(&mut self, name: &str, value: &str) -> bool {
        println!("header {name}: {value}");

        !name.eq_ignore_ascii_case("X-Debug-Token")
    }

    fn on_request_finished(&mut self, result: &ExecutionResult) {
        println!(
            "status {} with {} bytes in {:?}",
            result.status(),
            result.body().len(),
            self.started.elapsed(),
        );
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let script = directory
        .path()
        .join("report.php");
    fs::write(
        &script,
        r#"<?php
header('X-Debug-Token: 42');
error_log('The cache is empty');
echo 'done';
"#,
    )?;

    let result = Engine::execute_with_hooks(
        WebRequest::get().build(&script)?,
        RequestLog {
            started: Instant::now(),
        },
    )?;

    if result
        .header("X-Debug-Token")
        .is_some()
    {
        return Err("the dropped header reached the response".into());
    }
    if result.messages().count() != 1 {
        return Err("expected one PHP message".into());
    }

    Ok(())
}
