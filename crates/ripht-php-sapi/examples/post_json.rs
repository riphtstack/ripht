//! Sends a JSON body in a POST request and reads PHP's JSON reply.
//!
//! Run: `cargo run --example post_json`

use std::path::PathBuf;

use ripht_php_sapi::{Engine, WebRequest};
use serde_json::json;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let script_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts")
        .join("post_json.php");

    let data = json!({
        "user_id": 123,
        "action": "update_profile",
        "data": {
            "name": "Jane Smith",
            "email": "jane@example.com"
        }
    });

    let body = serde_json::to_vec(&data)?;

    let req = WebRequest::post()
        .content_type("application/json")
        .body(body)
        .build(&script_path)?;

    let result = Engine::execute(req)?;

    println!("Status: {}", result.status());

    let reply: serde_json::Value = serde_json::from_slice(result.body())?;
    println!("Response:\n{reply:#}");

    if reply["json_decoded"] != data {
        return Err("PHP decoded a different body".into());
    }

    Ok(())
}
