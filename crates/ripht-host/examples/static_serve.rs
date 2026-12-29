//! Static file serving end to end: resolver policy in, streamed HTTP
//! response out.
//!
//! Builds its own throwaway public root (an asset plus a precompressed
//! variant), resolves requests through `ServeResolver`, and streams the
//! chosen representation with `static_response` — including the
//! negotiated gzip pick and the fallthrough to the PHP front controller.
//!
//! Run from the workspace root with `RIPHT_PHP_SAPI_PREFIX` set:
//! `cargo run -p ripht-host --example static_serve`

use axum::http::{HeaderMap, Method};
use ripht_host::{ResolverConfig, ServePlan, ServeRequest, ServeResolver, static_response};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // A throwaway docroot: public/{index.php, app.css, app.css.gz}.
    let root = tempfile::tempdir()?;
    let public = root.path().join("public");
    std::fs::create_dir(&public)?;
    std::fs::write(public.join("index.php"), "<?php echo 'front controller';")?;
    std::fs::write(public.join("app.css"), "body { margin: 0 }\n")?;
    // A pre-made gzip of the same bytes (what a build step would produce).
    const APP_CSS_GZ: &[u8] = &[
        0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0xff, 0x4b, 0xca, 0x4f, 0xa9, 0x54,
        0xa8, 0x56, 0xc8, 0x4d, 0x2c, 0x4a, 0xcf, 0xcc, 0xb3, 0x52, 0x30, 0x50, 0xa8, 0xe5, 0x02,
        0x00, 0x8a, 0x43, 0xae, 0x67, 0x13, 0x00, 0x00, 0x00,
    ];
    std::fs::write(public.join("app.css.gz"), APP_CSS_GZ)?;

    let resolver = ServeResolver::new(root.path(), &ResolverConfig::default())?;

    // Plain request: the on-disk file streams back.
    let request = ServeRequest::get("/app.css");
    if let ServePlan::StaticFile(plan) = resolver.resolve(&request) {
        let response = static_response(plan, &Method::GET, &HeaderMap::new()).await?;
        println!("/app.css            -> {}", response.status());
    }

    // Accept-Encoding negotiation picks the precompressed variant.
    let request = ServeRequest::get("/app.css").accept_encoding("gzip");
    if let ServePlan::StaticFile(plan) = resolver.resolve(&request) {
        let response = static_response(plan, &Method::GET, &HeaderMap::new()).await?;
        println!(
            "/app.css (gzip)     -> {} encoding={:?}",
            response.status(),
            response.headers().get("content-encoding")
        );
    }

    // Anything else falls through to the front controller (PHP territory).
    match resolver.resolve(&ServeRequest::get("/profile/42")) {
        ServePlan::PhpFrontController(plan) => {
            println!(
                "/profile/42         -> front controller {}",
                plan.script_name
            );
        }
        other => println!("/profile/42         -> {other:?}"),
    }

    println!("static serve ok");

    Ok(())
}
