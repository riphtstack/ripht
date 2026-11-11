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
fn a_writer_failure_stops_php_and_the_engine_serves_the_next_request() {
    Engine::configure(
        SapiConfig::new()
            .sapi_name("cli")
            .pretty_name("Command Line Interface"),
    )
    .expect("configure PHP CLI engine");
    Engine::start().expect("start PHP CLI engine");
    let cwd = std::env::current_dir().expect("working directory");
    let directory = tempfile::Builder::new()
        .prefix("ripht-writer-")
        .tempdir()
        .expect("marker directory");
    let marker = directory.path().join("marker");
    let action = CommandAction::Inline {
        code: format!(
            "echo 'first'; flush(); echo 'second'; file_put_contents({marker:?}, 'ran on');"
        )
        .into(),
        arguments: Vec::new(),
    };
    let prepared = action.prepare(&cwd).expect("prepare inline command");

    let Err(CommandExecutionError::Delivery { error, result }) =
        prepared.execute_to_writer(RefusingWriter)
    else {
        panic!("a refused write is a delivery error");
    };
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    assert_eq!(result.exit_status(), 255);
    assert!(!marker.exists(), "PHP ran past the failed write");

    let next = CommandAction::Inline {
        code: "echo 'next';".into(),
        arguments: Vec::new(),
    }
    .prepare(&cwd)
    .expect("prepare next command");
    let result = next
        .execute_to_writer(io::sink())
        .expect("subsequent execution works");
    assert_eq!(result.exit_status(), 0);
}
