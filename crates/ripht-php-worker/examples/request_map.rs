//! Map a `PhpRequestFrame` into SAPI execution-context server variables and print them.
//!
//! Run from the workspace root with `<document-root>` and `<script>` arguments:
//! `cargo run -p ripht-php-worker --example request_map -- crates/ripht/examples/project/public crates/ripht/examples/project/public/index.php`

use std::error::Error;
use std::path::PathBuf;

use ripht_php_worker::PhpRequestFrame;
use ripht_php_worker::execution_context;
use serde_json::json;

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let document_root = PathBuf::from(args.next().ok_or("missing document-root argument")?);
    let script = PathBuf::from(args.next().ok_or("missing script argument")?);
    let frame: PhpRequestFrame = serde_json::from_value(json!({
        "version": ripht_php_worker::PHP_REQUEST_FRAME_VERSION,
        "method": "GET",
        "protocol": "HTTP/1.1",
        "request_uri": "/status?full=1",
        "query_string": "full=1",
        "headers": [["host", [108, 111, 99, 97, 108, 104, 111, 115, 116]]],
        "body": [],
        "script_filename": script,
        "script_name": "/index.php",
        "path_info": "/status",
        "document_root": document_root,
        "authority": null,
        "target_scheme": null,
        "connection": {
            "remote_addr": "127.0.0.1:49152",
            "local_addr": "127.0.0.1:8080",
            "tls": false
        }
    }))?;

    for (name, value) in execution_context(&frame)?.server_vars() {
        println!("{name} = {}", String::from_utf8_lossy(value));
    }

    Ok(())
}
