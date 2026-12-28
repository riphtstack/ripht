//! A request runs with the INI settings PHP started with.
//!
//! Its own test binary: `SapiConfig` must precede the first `start()`, and PHP
//! boots once per process.

use ripht_php_sapi::{
    CliRequest, Engine, ExecutionContext, SapiConfig, WebRequest,
};

const STARTUP: [(&str, &str); 5] = [
    ("display_errors", "0"),
    ("log_errors", "0"),
    ("html_errors", "1"),
    ("implicit_flush", "1"),
    ("output_buffering", "4096"),
];

/// The settings of [`STARTUP`] as `request` reads them, then the number of
/// output buffers PHP started for it.
fn settings(request: ExecutionContext) -> String {
    Engine::execute(request)
        .expect("settings request")
        .text()
}

#[test]
fn a_request_keeps_the_settings_php_started_with() {
    let config = STARTUP.into_iter().fold(
        SapiConfig::new().ignore_php_ini(true),
        |config, (key, value)| config.ini_entry(key, value),
    );
    Engine::configure(config).expect("configuration before startup");

    let directory = tempfile::tempdir().expect("script directory");
    let script = directory
        .path()
        .join("settings.php");
    std::fs::write(
        &script,
        "<?php foreach (['display_errors', 'log_errors', 'html_errors', 'implicit_flush', 'output_buffering'] as $name) { echo ini_get($name), '|'; } echo ob_get_level();",
    )
    .expect("settings script");

    assert_eq!(
        settings(
            WebRequest::get()
                .build(&script)
                .expect("web request")
        ),
        "0|0|1|1|4096|1"
    );
    assert_eq!(
        settings(
            CliRequest::new()
                .build(&script)
                .expect("CLI request")
        ),
        "0|0|0|1|4096|1",
        "a CLI request turns HTML errors off, as php-cli does"
    );
}
