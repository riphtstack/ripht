//! The engine refuses to start when session upload progress survives startup.
//!
//! An unbalanced quote in an earlier startup entry makes PHP's INI scanner
//! swallow the forced `session.upload_progress.enabled=0`, and PHP ignores the
//! parse error. Startup reads the setting back and fails instead.
//!
//! Its own binary: a failed startup is final for the process.

use ripht_php_sapi::{RiphtSapi, SapiConfig, SapiError};

#[test]
fn an_entry_that_swallows_the_forced_line_fails_startup() {
    let directory = tempfile::tempdir().expect("INI directory");
    let ini = directory
        .path()
        .join("php.ini");
    std::fs::write(&ini, "session.upload_progress.enabled=1\n")
        .expect("write php.ini");

    RiphtSapi::configure(
        SapiConfig::new()
            .ini_path(
                ini.to_str()
                    .expect("UTF-8 INI path"),
            )
            .ini_entry("error_log", "\"/tmp/unterminated"),
    )
    .expect("configure precedes the first start()");

    let error = RiphtSapi::start()
        .expect_err("startup must not serve with upload progress on");
    assert!(
        matches!(&error, SapiError::InitializationFailed(message) if message.contains("CVE-2026-115560")),
        "{error}"
    );
}
