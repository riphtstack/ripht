//! Execute one web-style PHP request through the stable execution facade.
//!
//! Run from the workspace root:
//! `cargo run -p ripht --example execute_php --locked --offline`

use std::path::PathBuf;

use ripht::{execution::WebRequest, run};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let request = WebRequest::get()
        .uri("/hello?name=Rust")
        .header("Accept", "application/json")
        .build(example_script("request.php"))?;
    let result = run(request)?;
    let body = result.text();

    println!("status: {}", result.status());
    println!(
        "content-type: {}",
        result.header("Content-Type").unwrap_or("<not provided>")
    );
    print!("{body}");

    if result.exit_status() != 0 {
        return Err(format!("PHP exited with status {}", result.exit_status()).into());
    }
    if result.has_errors() {
        for message in result.errors() {
            eprintln!("{:?}: {}", message.level, message.message);
        }
        return Err("PHP emitted diagnostics".into());
    }
    if result.status() != 200
        || result.header("Content-Type") != Some("application/json")
        || body != "{\"hello\":\"Rust\",\"engine\":\"ripht\"}\n"
    {
        return Err("PHP returned an unexpected response".into());
    }

    Ok(())
}

fn example_script(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("examples/php")
        .join(name)
}
