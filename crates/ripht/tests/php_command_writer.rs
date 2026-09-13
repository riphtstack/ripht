#![cfg(feature = "run")]

use std::io::{self, Write};

use ripht::Engine;
use ripht::advanced::execution::SapiConfig;
use ripht::command::{CommandAction, CommandExecutionError};

struct RefusingWriter;

impl Write for RefusingWriter {
    fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
        Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "fixture writer closed",
        ))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn writer_failure_is_typed_and_the_engine_finishes_the_request() {
    let engine = Engine::configure(
        SapiConfig::new()
            .sapi_name("cli")
            .pretty_name("Command Line Interface"),
    )
    .map(|()| Engine::instance())
    .expect("configure PHP CLI engine");
    let cwd = std::env::current_dir().expect("working directory");
    let action = CommandAction::Inline {
        code: "echo 'first'; flush(); echo 'second';".into(),
        arguments: Vec::new(),
    };
    let prepared = action.prepare(&cwd).expect("prepare inline command");

    assert!(matches!(
        prepared.execute_to_writer(&engine, RefusingWriter),
        Err(CommandExecutionError::Output(error))
            if error.kind() == io::ErrorKind::BrokenPipe
    ));

    let next = CommandAction::Inline {
        code: "echo 'next';".into(),
        arguments: Vec::new(),
    }
    .prepare(&cwd)
    .expect("prepare next command");
    let result = next
        .execute_to_writer(&engine, io::sink())
        .expect("subsequent execution works");
    assert_eq!(result.exit_status(), 0);
}
