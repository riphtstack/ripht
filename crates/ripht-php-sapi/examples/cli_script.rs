//! Command-line style execution: `$argv`, environment variables, piped
//! input, and exit statuses — like running `php script.php args...`.
//!
//! Arguments are byte-exact end to end: a non-UTF-8 `OsString` argument
//! reaches PHP unchanged. A non-zero `exit()` is not a Rust error — it
//! lands in `ExecutionResult::exit_status`.
//!
//! Run: `cargo run --example cli_script`

use std::path::PathBuf;

use ripht_php_sapi::{CliRequest, RiphtSapi};

fn script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/cli_demo.php")
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    RiphtSapi::start()?;

    // A successful run. with_stdin() feeds PHP's request input stream —
    // the script reads it via php://input (the STDIN constant stays bound
    // to the host process's real stdin).
    let request = CliRequest::new()
        .with_arg("build")
        .with_arg("--verbose")
        .with_env("GREETING", "hello from Rust")
        .with_stdin("piped input\n")
        .build(script())?;

    let result = RiphtSapi::execute(request)?;
    print!("{}", result.body_string());
    assert_eq!(result.exit_status(), 0);

    // A failing run: exit(3) comes back as an exit status, not an Err.
    let request = CliRequest::new()
        .with_arg("--fail")
        .build(script())?;

    let result = RiphtSapi::execute(request)?;
    println!("exit status: {}", result.exit_status());
    assert_eq!(result.exit_status(), 3);

    println!("cli script ok");

    Ok(())
}
