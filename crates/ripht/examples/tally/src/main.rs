//! Tally, a small invoicing and receipt app shipped as a single executable.
//!
//! `build.rs` puts the PHP app in `app/` inside this program, which then needs no
//! PHP, Composer, or other file beside it. The first start unpacks the app into
//! the user's cache directory. On Windows, the program opens the directory `app`
//! beside the executable instead, so ship the two together.
//!
//! Run from the workspace root with `RIPHT_PHP_SAPI_PREFIX` set:
//!
//! - `cargo run -p tally -- serve` serves on `http://127.0.0.1:8747`:
//!   `/invoices/1001`, `/receipts/1001`, which a PHP child prints, and
//!   `/month-end`, which takes a second.
//! - `cargo run -p tally -- run SCRIPT` runs a PHP script from any directory. It
//!   uses the app's classes without a `require`:
//!   `<?php echo Tally\Invoice::numbered(1001)->total();`. Only the server starts
//!   PHP children, so `Tally\ReceiptPrinter` does not work in a script.

use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::io::{self, IsTerminal};
use std::process::ExitCode;

use ripht::advanced::execution::php_path;
use ripht::advanced::extension::{ChildBoot, RuntimeFloorExtension};
use ripht::command::{self, Command};
use ripht::extension::ExtensionSet;
use ripht::{App, Engine};

const USAGE: &str = "usage: tally serve [ADDRESS]\n       tally run SCRIPT [ARGUMENT...]";

fn main() -> ExitCode {
    tally().unwrap_or_else(|error| {
        eprintln!("tally: {error}");
        ExitCode::FAILURE
    })
}

fn tally() -> Result<ExitCode, Box<dyn Error>> {
    let app = load_app()?
        .php_ini("display_errors", "Off")
        .extensions(|| ExtensionSet::default().add(RuntimeFloorExtension).build())
        .children(ChildBoot::new(
            "vendor/autoload.php",
            "Tally\\ReceiptPrinter::run",
        ));
    // The server's workers and their PHP children run this program from the start.
    if ripht::worker::dispatch_with(&app)? {
        return Ok(ExitCode::SUCCESS);
    }

    let arguments: Vec<OsString> = env::args_os().skip(1).collect();
    match &arguments[..] {
        [command] if command == "serve" => serve(app, "127.0.0.1:8747"),
        [command, address] if command == "serve" => serve(app, &address.to_string_lossy()),
        [command, script @ ..] if command == "run" && !script.is_empty() => run(&app, script),
        _ => {
            eprintln!("{USAGE}");
            Ok(ExitCode::from(2))
        }
    }
}

#[cfg(unix)]
fn load_app() -> ripht::Result<App> {
    App::embedded(ripht::include_app!())
}

#[cfg(windows)]
fn load_app() -> Result<App, Box<dyn Error>> {
    Ok(App::discover(env::current_exe()?.with_file_name("app"))?)
}

fn serve(app: App, address: &str) -> Result<ExitCode, Box<dyn Error>> {
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_ansi(io::stderr().is_terminal())
        // By default, a failed write ends the program once its terminal closes.
        .log_internal_errors(false)
        .init();

    eprintln!("tally: starting on http://{address}");
    app.serve(address).workers(4).run()?;
    Ok(ExitCode::SUCCESS)
}

/// Runs a script as `php` does, after the app's autoloader.
fn run(app: &App, script: &[OsString]) -> Result<ExitCode, Box<dyn Error>> {
    let mut command = Command::parse(script)?;
    let autoload = app.root().join("vendor/autoload.php");
    let prepend = format!("auto_prepend_file=\"{}\"", php_path(&autoload).display());
    command.startup.directives.push(prepend.into());

    Engine::configure(command.startup.sapi_config(&env::current_exe()?)?)?;
    let result = command.action.prepare()?.execute_to_stdout()?;
    Ok(ExitCode::from(command::exit_code(&result)))
}
