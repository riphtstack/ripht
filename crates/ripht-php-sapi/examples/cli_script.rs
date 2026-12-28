//! Command-line style execution: `$argv`, environment variables, piped
//! input, and exit statuses — like running `php script.php args...`.
//!
//! Arguments are byte-exact end to end: a non-UTF-8 `OsString` argument
//! reaches PHP unchanged. A non-zero `exit()` is not a Rust error — it
//! lands in `ExecutionResult::exit_status`.
//!
//! Run: `cargo run --example cli_script`

use std::path::PathBuf;

use ripht_php_sapi::{CliRequest, Engine};

fn script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/cli_demo.php")
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // A successful run. input() feeds PHP's request input stream —
    // the script reads it via php://input (the STDIN constant stays bound
    // to the host process's real stdin).
    let request = CliRequest::new()
        .arg("build")
        .arg("--verbose")
        .env("GREETING", "hello from Rust")
        .input("piped input\n")
        .build(script())?;

    let result = Engine::execute(request)?;
    print!("{}", result.text());
    if result.exit_status() != 0 {
        return Err(format!("PHP exited with {}", result.exit_status()).into());
    }

    // A failing run: exit(3) comes back as an exit status, not an Err.
    let request = CliRequest::new()
        .arg("--fail")
        .build(script())?;

    let result = Engine::execute(request)?;
    println!("exit status: {}", result.exit_status());
    if result.exit_status() != 3 {
        return Err("expected exit status 3".into());
    }

    Ok(())
}
