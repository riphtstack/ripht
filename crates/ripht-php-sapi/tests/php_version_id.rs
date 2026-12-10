#![cfg(php_linked)]

use std::path::PathBuf;

use ripht_php_sapi::{CliRequest, Engine, PHP_VERSION_ID};

/// A linked build carries a real version, checked the way a dependent crate checks it.
const _: () = assert!(PHP_VERSION_ID >= 80_000);

/// The constant names the PHP the crate links: the engine reports the same
/// `PHP_VERSION_ID` from inside a script.
#[test]
fn the_constant_matches_the_linked_engine() {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/php_version_id.php");
    let result = Engine::execute(
        CliRequest::new()
            .build(&script)
            .expect("the script request builds"),
    )
    .expect("the script runs");

    assert_eq!(result.text().trim(), PHP_VERSION_ID.to_string());
}
