//! `$_SERVER` built after a script reassigned `$argv` leaves the global alone.
//!
//! PHP builds `$_SERVER` when a script first uses it. php-cli registers the
//! global `$argv` and `$argc` once, before the script runs, and never again;
//! replacing them then would also run the replaced value's destructor in the
//! middle of the script.

use std::path::PathBuf;

use ripht_php_sapi::{CliRequest, RiphtSapi};

#[test]
fn building_server_variables_keeps_a_reassigned_argv() {
    RiphtSapi::start().expect("the engine starts");
    let directory = tempfile::Builder::new()
        .prefix("ripht-argv-globals-")
        .tempdir()
        .unwrap();
    let script = directory
        .path()
        .join("index.php");
    // `$_SERVER` is built while the file naming it compiles, so it is first
    // named in a file included after the reassignment.
    std::fs::write(
        &script,
        "<?php $argv = new class { public function __destruct() { echo 'destructed;'; } }; \
         $argc = 'set'; include __DIR__ . '/server.php';",
    )
    .unwrap();
    std::fs::write(
        directory
            .path()
            .join("server.php"),
        "<?php echo count($_SERVER['argv']), ';', $_SERVER['argc'], ';', \
         is_object($argv) ? 'kept' : 'replaced', ';', $argc, ';';",
    )
    .unwrap();

    let result = RiphtSapi::execute(
        CliRequest::new()
            .build(PathBuf::from(&script))
            .unwrap(),
    )
    .expect("the script runs");

    assert_eq!(result.body_string(), "1;1;kept;set;destructed;");
}
