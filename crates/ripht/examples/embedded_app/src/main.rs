//! Serves the PHP application in `hello/`, which `build.rs` puts inside this
//! executable, so the executable runs without that directory.
//!
//! Run from the workspace root with `RIPHT_PHP_SAPI_PREFIX` set:
//! `cargo run -p ripht-embedded-app`, then
//! `curl 'http://127.0.0.1:8747/hello?name=Rust'`.

use ripht::App;

fn main() -> ripht::Result<()> {
    let address = std::env::args().nth(1);
    let app = App::embedded(ripht::include_app!())?;

    app.serve(address.as_deref().unwrap_or("127.0.0.1:8747"))
        .workers(4)
        .run()
}
