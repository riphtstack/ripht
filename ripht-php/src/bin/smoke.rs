//! C0 smoke: bring up the engine with the ripht_* native contract and confirm
//! the PHP side sees every native the contract promises.

use ripht_php_host::host;

fn main() {
    host::configure_and_start();
    let result = host::run(host::php_path("smoke.php"), &[]);
    print!("{}", result.body_string());
    std::process::exit(result.exit_status());
}
