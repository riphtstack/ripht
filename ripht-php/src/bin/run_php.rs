//! Generic PHP entrypoint runner: register the native contract, start the engine,
//! run the script named on the command line (plus KEY=VALUE env), print, exit.
//! Stage tests drive this.

use std::path::PathBuf;

use ripht_php_host::host;

fn main() {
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
