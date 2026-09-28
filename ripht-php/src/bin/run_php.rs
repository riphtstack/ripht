//! Generic PHP entrypoint runner: register the native contract, start the engine,
//! run the script named on the command line (plus KEY=VALUE env), print, exit.
//! Stage tests drive this.

use std::path::PathBuf;

use ripht_php_host::{duplex, host};

fn main() {
    // The endpoint set is frozen BEFORE the fork-child branch, so a re-exec'd sibling
    // boots with the same endpoints as the process that spawned it.
    let installed = duplex::EndpointSet::default()
        .contributor(duplex::ECHO)
        .build()
        .and_then(duplex::Endpoints::install);

    if let Err(error) = installed {
        eprintln!("[run_php] {error}");
        std::process::exit(1);
    }

    // A Rust-owned fork re-execs this binary with the child-boot marker set; that
    // path reads its inputs off the inherited socket, never from argv.
    if host::is_fork_child() {
        host::run_fork_child();
    }

    let script = std::env::args()
        .nth(1)
        .expect("usage: run_php <script.php> [KEY=VALUE ...]");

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
        eprintln!("[run_php] php reported errors");
    }
    std::process::exit(result.exit_status());
}
