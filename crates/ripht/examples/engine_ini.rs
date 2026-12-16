//! Start PHP with the `[php.ini]` entries of an app's `ripht.toml`, one of them
//! from a nested `[php.ini.opcache]` table and overridden by `App::php_ini`,
//! then show that a directive PHP does not know is refused by name. Exits
//! non-zero when a claim fails.
//!
//! PHP starts once per process with one set of entries, so the refused
//! directive runs in a child of this example.
//!
//! Run from the workspace root with `RIPHT_PHP_SAPI_PREFIX` set:
//! `cargo run -p ripht --features full --example engine_ini`

use std::error::Error;
use std::path::PathBuf;
use std::process::Command;

use ripht::App;

const UNKNOWN_DIRECTIVE: &str = "--unknown-directive";

fn main() -> Result<(), Box<dyn Error>> {
    if std::env::args().nth(1).as_deref() == Some(UNKNOWN_DIRECTIVE) {
        return unknown_directive();
    }

    let app = App::discover(app_root())?
        .load_config()?
        .php_ini("opcache.memory_consumption", "128");
    let result = app.get("/").send()?;
    print!("{}", result.text());
    assert_eq!(result.status(), 200, "{}", result.text());
    assert_eq!(
        result.text(),
        "memory_limit=64M\nopcache.memory_consumption=128\nopcache.revalidate_freq=7\n"
    );

    let child = Command::new(std::env::current_exe()?)
        .arg(UNKNOWN_DIRECTIVE)
        .output()?;
    let refusal = String::from_utf8(child.stdout)?;
    print!("{refusal}");
    assert!(
        child.status.success(),
        "{refusal}{}",
        String::from_utf8_lossy(&child.stderr)
    );
    assert!(refusal.contains("\"memory_limt\""), "{refusal}");
    assert!(refusal.contains("App::php_ini"), "{refusal}");

    Ok(())
}

fn unknown_directive() -> Result<(), Box<dyn Error>> {
    let sent = App::discover(app_root())?
        .load_config()?
        .php_ini("memory_limt", "1G")
        .get("/")
        .send();
    match sent {
        Ok(result) => Err(format!("PHP served a misspelled directive: {}", result.text()).into()),
        Err(error) => {
            println!("refused: {error}");
            Ok(())
        }
    }
}

fn app_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples/php/engine_ini")
}
