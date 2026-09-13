//! PHP-compatible execution through the Ripht facade.

use std::error::Error;
use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::process::ExitCode;

use clap::Args;
use ripht::Engine;
use ripht::advanced::execution::SapiConfig;
use ripht::command::{self, Command, CommandStartup, IniSelection};

#[derive(Debug, Args)]
pub(super) struct RunArgs {
    /// PHP options, a script, and its arguments.
    #[arg(value_name = "PHP_ARG", num_args = 0.., allow_hyphen_values = true, trailing_var_arg = true)]
    arguments: Vec<OsString>,
}

pub(super) fn execute(
    args: RunArgs,
    config_file: Option<&Path>,
) -> Result<ExitCode, Box<dyn Error>> {
    if config_file.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "ripht run accepts PHP -c for php.ini; Ripht --config applies to application commands",
        )
        .into());
    }
    let command = Command::parse(&args.arguments)?;
    let startup = configure(command.startup)?;
    let php = Engine::configure(startup).map(|()| Engine::instance())?;
    let working_dir = std::env::current_dir()?;
    let prepared = command.action.prepare(&working_dir)?;
    let result = prepared.execute_to_stdout(&php)?;

    Ok(ExitCode::from(command::exit_code(&result)))
}

fn configure(startup: CommandStartup) -> Result<SapiConfig, Box<dyn Error>> {
    let executable = std::env::current_exe()?
        .into_os_string()
        .into_string()
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "PHP executable path is not UTF-8",
            )
        })?;
    let mut config = SapiConfig::new()
        .sapi_name("cli")
        .pretty_name("Command Line Interface")
        .phpinfo_as_text(true)
        .ignore_cwd_ini(false)
        .executable_location(executable);

    match startup.ini {
        IniSelection::Default => {}
        IniSelection::Ignore => config = config.ignore_php_ini(true),
        IniSelection::Path(path) => {
            let path = path.into_string().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "PHP ini path is not UTF-8")
            })?;
            config = config.ini_path(path);
        }
    }

    for directive in startup.directives {
        let directive = directive.into_string().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "PHP ini directive is not UTF-8",
            )
        })?;
        let (key, value) = directive.split_once('=').unwrap_or((&directive, "1"));
        if key.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "PHP ini key is empty").into());
        }
        config = config.ini_entry(key, value);
    }

    Ok(config)
}
