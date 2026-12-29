//! Pass this program's arguments to the Composer inside it.
//!
//! Run from the workspace root:
//! `cargo run -p ripht --features composer --example composer_program --locked --offline -- --version`

use std::env;
use std::io;
use std::process::ExitCode;

use ripht::command::run_if_named_php;
use ripht::composer::Composer;

fn main() -> io::Result<ExitCode> {
    if let Some(code) = run_if_named_php() {
        return Ok(code);
    }

    let arguments: Vec<_> = env::args_os().skip(1).collect();
    if arguments.is_empty() {
        println!("usage: composer_program <Composer command> [arguments]");
        return Ok(ExitCode::SUCCESS);
    }

    let composer = Composer::in_dir(env::current_exe()?.with_file_name("composer"))?;
    let status = composer.command().args(arguments).status()?;
    Ok(status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .map_or(ExitCode::FAILURE, ExitCode::from))
}
