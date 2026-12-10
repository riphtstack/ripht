//! Run PHP with command-line arguments through the stable execution facade.
//!
//! Run from the workspace root:
//! `cargo run -p ripht --example cli_request --locked --offline`

use std::path::PathBuf;

use ripht::{Engine, execution::CliRequest};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let script = example_script("cli.php");
    let request = CliRequest::new()
        .arg("build")
        .arg("--verbose")
        .env("GREETING", "hello from Rust")
        .input("piped input\n")
        .build(&script)?;
    let result = Engine::execute(request)?;
    let body = result.text();

    print!("{body}");
    if result.exit_status() != 0 {
        return Err(format!("PHP exited with status {}", result.exit_status()).into());
    }
    if body
        != "{\"argv\":[\"build\",\"--verbose\"],\"greeting\":\"hello from Rust\",\"input\":\"piped input\\n\"}\n"
    {
        return Err("PHP observed unexpected CLI request data".into());
    }

    let failed = CliRequest::new().arg("--fail").build(script)?;
    let result = Engine::execute(failed)?;

    println!("second exit status: {}", result.exit_status());
    if result.exit_status() != 3 {
        return Err("expected PHP exit status 3".into());
    }

    Ok(())
}

fn example_script(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("examples/php")
        .join(name)
}
