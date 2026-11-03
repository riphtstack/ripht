//! `PHP_BINARY` is the executable location as given. PHP itself resolves the
//! location's symlinks; a `php` symlink to a host binary must stay `php`, so
//! that running `PHP_BINARY` reaches the host as php again.
//!
//! Its own binary: configuration happens once per process.

#![cfg(unix)]

use ripht_php_sapi::{CliRequest, RiphtSapi, SapiConfig};

#[test]
fn php_binary_keeps_a_symlinked_location_as_given() {
    let directory = std::env::temp_dir()
        .join(format!("ripht-php-binary-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let link = directory.join("php");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(std::env::current_exe().unwrap(), &link)
        .unwrap();

    RiphtSapi::configure(
        SapiConfig::new().executable_location(link.to_str().unwrap()),
    )
    .expect("configure precedes start");
    RiphtSapi::start().expect("the engine starts");
    let result = RiphtSapi::execute_cli(
        CliRequest::new().build_inline(
            r#"echo PHP_BINARY, "|", constant("PHP_BINARY"), "|"; debug_zval_dump((new ReflectionConstant("PHP_BINARY"))->getValue());"#,
        ),
    )
    .expect("the request runs");
    let _ = std::fs::remove_dir_all(&directory);

    let link = link.to_str().unwrap();
    // Interned, as PHP registers it: requests share it without counting.
    assert_eq!(
        result.body_string(),
        format!("{link}|{link}|string({}) \"{link}\" interned\n", link.len())
    );
}
