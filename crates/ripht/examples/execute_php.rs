//! Execute one web-style PHP request through the stable execution facade.
//!
//! Run from the workspace root:
//! `cargo run -p ripht --example execute_php --locked --offline`

use std::path::PathBuf;

use ripht::{Engine, execution::WebRequest, run};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let engine = Engine::try_instance()?;
    let request = WebRequest::get()
        .with_uri("/hello?name=Rust")
        .with_header("Accept", "application/json")
        .build(example_script("request.php"))?;
    let result = run(&engine, request)?;
    let body = result.body_string();

    println!("status: {}", result.status_code());
    println!(
        "content-type: {}",
        result
            .header_val("Content-Type")
            .unwrap_or("<not provided>")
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
    if result.status_code() != 200
        || result.header_val("Content-Type") != Some("application/json")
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
