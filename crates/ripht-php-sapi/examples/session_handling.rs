//! Demonstrates PHP session management with cookie tracking across requests.
//!
//! Run: `cargo run --example session_handling`

use std::path::PathBuf;

use ripht_php_sapi::{Engine, WebRequest};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let script_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts")
        .join("session.php");

    let exec1 = WebRequest::get().build(&script_path)?;
    let result1 = Engine::execute(exec1)?;

    println!("First request - Status: {}", result1.status());
    println!("Response: {}", result1.text());

    let session_cookie = result1
        .headers()
        .find(|h| {
            h.name()
                .eq_ignore_ascii_case("Set-Cookie")
        })
        .and_then(|h| {
            if h.value()
                .starts_with("PHPSESSID=")
            {
                h.value()
                    .split(';')
                    .next()
                    .map(|s| s.to_string())
            } else {
                None
            }
        });

    if let Some(cookie_val) = session_cookie {
        println!("Session cookie: {}", cookie_val);

        let exec2 = WebRequest::get()
            .raw_cookie_header(&cookie_val)
            .build(&script_path)?;

        let result2 = Engine::execute(exec2)?;
        println!("Second request - Status: {}", result2.status());
        println!("Response: {}", result2.text());
    } else {
        eprintln!("No session cookie found in response");
    }

    Ok(())
}
