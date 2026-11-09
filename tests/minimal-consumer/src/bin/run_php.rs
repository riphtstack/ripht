//! Links the embedded engine from outside the Ripht workspace and runs one
//! PHP script, printing the linked `PHP_VERSION`.

use std::error::Error;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use ripht::{Engine, execution::CliRequest};

fn main() -> Result<(), Box<dyn Error>> {
    let script = std::env::temp_dir().join(format!("ripht-consumer-{}.php", std::process::id()));
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&script)?
        .write_all(b"<?php echo PHP_VERSION, \"\\n\";")?;
    let output = run(&script);
    let removed = fs::remove_file(&script);
    print!("{}", output?);
    removed?;
    Ok(())
}

fn run(script: &Path) -> Result<String, Box<dyn Error>> {
    let result = Engine::execute(CliRequest::new().build(script)?)?;
    if result.exit_status() != 0 {
        return Err(format!("PHP exited with status {}", result.exit_status()).into());
    }
    Ok(result.body_string())
}
