//! Test-only PHP entrypoint runner that contributes the console session endpoint. It is
//! the `run_php` program with one different contributor, standing in for the stage-(4)
//! `ConsoleExtension` until that extension registers the same endpoint itself. The
//! `ripht-php-host` lib stays consumer-blind: the console is a dev-dependency, named only
//! here and in the c24 stage. The c24 stage drives this binary.

use std::path::PathBuf;

use ripht_php_host::duplex::{self, Contributor, EndpointError, EndpointRegistry};
use ripht_php_host::host;

/// Claims `"console"` for the console's session handler.
const CONSOLE_SESSION: Contributor = Contributor {
    name: "console-session",
    register: register_console,
};

fn register_console(registry: &mut EndpointRegistry<'_>) -> Result<(), EndpointError> {
    registry.endpoint("console", ripht_console::session::console_session)
}

fn main() {
    // The endpoint set is frozen BEFORE the fork-child branch, so a re-exec'd sibling
    // boots with the same endpoints as the process that spawned it.
    let installed = duplex::EndpointSet::default()
        .contributor(CONSOLE_SESSION)
        .build()
        .and_then(duplex::Endpoints::install);

    if let Err(error) = installed {
        eprintln!("[run_php_console] {error}");
        std::process::exit(1);
    }

    // A Rust-owned fork re-execs this binary with the child-boot marker set; that
    // path reads its inputs off the inherited socket, never from argv.
    if host::is_fork_child() {
        host::run_fork_child();
    }

    let script = std::env::args()
        .nth(1)
        .expect("usage: run_php_console <script.php> [KEY=VALUE ...]");

    let envs: Vec<(String, String)> = std::env::args()
        .skip(2)
        .filter_map(|pair| {
            pair.split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
        })
        .collect();
    let env_refs: Vec<(&str, &str)> = envs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();

    host::configure_and_start();
    let result = host::run(PathBuf::from(script), &env_refs);

    print!("{}", result.body_string());
    if result.has_errors() {
        eprintln!("[run_php_console] php reported errors");
    }
    std::process::exit(result.exit_status());
}
