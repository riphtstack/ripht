//! Serves the PHP application in `hello/`, which `build.rs` puts inside this
//! executable, so the executable runs without that directory.
//!
//! The first argument is the directory the application is unpacked under, and
//! the optional second argument is the bind address (`127.0.0.1:8747` by
//! default). Run from the workspace root with `RIPHT_PHP_SAPI_PREFIX` set:
//! `cargo run -p ripht-embedded-app -- target/embedded-app`
//! `cargo run -p ripht-embedded-app -- target/embedded-app 127.0.0.1:9000`
//! Then `curl 'http://127.0.0.1:8747/hello?name=Rust'`.

use std::error::Error;

use ripht::App;

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let cache_dir = args
        .next()
        .ok_or("usage: ripht-embedded-app CACHE_DIR [ADDRESS]")?;
    let address = args.next();

    App::embedded(ripht::include_app!().cache_dir(cache_dir))?
        .serve(address.as_deref().unwrap_or("127.0.0.1:8747"))
        .workers(4)
        .run()?;
    Ok(())
}
