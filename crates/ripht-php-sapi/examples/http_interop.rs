//! `http`-crate interop: turn a real `http::Request` into a PHP execution
//! and the result back into an `http::Response` (both behind the default
//! `http` feature).
//!
//! This is the recommended path for hosts already speaking `http` types —
//! no hand-mapping of methods, URIs, or headers.
//!
//! Run: `cargo run --example http_interop`

use std::path::PathBuf;

use ripht_php_sapi::{Engine, from_http_request};

fn script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/post_json.php")
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Any http::Request works — from axum, hyper, or built by hand.
    let request = http::Request::builder()
        .method("POST")
        .uri("/api/users?id=42")
        .header("content-type", "application/json")
        .header("x-request-id", "demo-1")
        .body(r#"{"name":"Alice"}"#)?;

    // Method, URI (query string included), headers (as HTTP_* server
    // vars), and body all map across automatically.
    let ctx = from_http_request(request, script())?;
    let result = Engine::execute(ctx)?;

    // ...and back: status, headers, and body as an http::Response.
    let response = result.into_http_response();
    println!("status:  {}", response.status());
    println!(
        "type:    {:?}",
        response
            .headers()
            .get("content-type")
    );
    println!("body:    {}", String::from_utf8_lossy(response.body()));

    let echoed: serde_json::Value = serde_json::from_slice(response.body())?;
    if echoed["json_decoded"]["name"] != "Alice" {
        return Err("PHP did not receive the request body".into());
    }

    Ok(())
}
