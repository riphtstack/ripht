//! OPcache under the `embed` SAPI name.
//!
//! Its own test binary: INI is configured before the first `start()`, and PHP
//! boots once per process.

#![cfg(php_linked)]

use ripht_php_sapi::{Engine, SapiConfig, WebRequest};

#[test]
fn opcache_caches_the_script_while_php_reads_embed() {
    Engine::configure(
        SapiConfig::new()
            .ini_entry("opcache.enable", "1")
            .ini_entry("opcache.file_update_protection", "0"),
    )
    .expect("configure precedes the first start()");
    let directory = tempfile::Builder::new()
        .prefix("ripht-opcache-")
        .tempdir()
        .unwrap();
    let script = directory
        .path()
        .join("status.php");
    std::fs::write(
        &script,
        "<?php $status = opcache_get_status(false); echo json_encode([PHP_SAPI, php_sapi_name(), \
         $status !== false && $status['opcache_enabled'], opcache_is_script_cached(__FILE__)]);",
    )
    .unwrap();

    let result = Engine::execute(
        WebRequest::get()
            .build(&script)
            .expect("the request builds"),
    )
    .expect("the script runs");

    assert_eq!(result.text(), r#"["embed","embed",true,true]"#);
}
