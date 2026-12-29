//! Serve an app with a typed PHP function and an engine-start INI entry on two
//! linked workers, then show both inside a worker through one HTTP request.
//! Exits non-zero when a claim fails or startup, the request or shutdown
//! misses its deadline.
//!
//! The workers are this executable started again, so `main` builds the same
//! `App` in both and hands a worker process to `dispatch_with` before Tokio.
//!
//! Run from the workspace root with `RIPHT_PHP_SAPI_PREFIX` set:
//! `cargo run -p ripht --features serve,native --example serve_functions`

use std::error::Error;
use std::path::Path;
use std::time::Duration;

use ripht::{App, PhpNamespace, ShutdownRequest};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

const DEADLINE: Duration = Duration::from_secs(30);

fn main() -> Result<(), Box<dyn Error>> {
    let php = PhpNamespace::new("Cedar\\Cable\\Native")?;
    let gauge = php.function("gauge", ["awg"], |awg: i64| format!("{awg} AWG copper"))?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/php/serve_functions");
    let app = App::discover(root)?
        .functions([gauge])?
        .php_ini("memory_limit", "48M");

    if ripht::worker::dispatch_with(&app)? {
        return Ok(());
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve(app))
}

async fn serve(app: App) -> Result<(), Box<dyn Error>> {
    let server = timeout(DEADLINE, app.serve("127.0.0.1:0").workers(2).start())
        .await
        .map_err(|_| "the server did not start within the deadline")??;
    let control = server.control();
    let address = server.local_address();
    println!("listening on http://{address}");

    let response = timeout(DEADLINE, get(address)).await;
    let workers = control.snapshot()?.workers().len();
    let shutdown = ShutdownRequest::graceful()
        .reason("example complete")
        .drain(Duration::from_secs(2))
        .deadline(Duration::from_secs(5))
        .build()?;
    let outcome = match timeout(DEADLINE, server.shutdown(shutdown)).await {
        Ok(outcome) => outcome?,
        Err(_) => {
            control
                .shutdown(ShutdownRequest::forced(Some("example deadline".to_owned())))
                .await?;
            return Err("the server did not stop within the deadline".into());
        }
    };

    let response = response.map_err(|_| "the request did not finish within the deadline")??;
    print!("{response}");
    println!(
        "{workers} workers; stopped with {} abandoned requests",
        outcome.abandoned_request_ids.len()
    );
    assert!(response.starts_with("HTTP/1.0 200"), "{response}");
    assert!(
        response.ends_with("\r\n\r\n12 AWG copper\nmemory_limit=48M\n"),
        "{response}"
    );
    assert_eq!(workers, 2);
    assert!(outcome.abandoned_request_ids.is_empty());

    Ok(())
}

async fn get(address: std::net::SocketAddr) -> std::io::Result<String> {
    let mut stream = TcpStream::connect(address).await?;
    stream
        .write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .await?;
    let mut response = String::new();
    stream.read_to_string(&mut response).await?;
    Ok(response)
}
