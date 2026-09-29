#![cfg(feature = "run")]

use std::cell::Cell;
use std::io::{self, Write};
use std::rc::Rc;

use ripht::Engine;
use ripht::advanced::execution::SapiConfig;
use ripht::command::CommandAction;

#[derive(Default)]
struct Calls {
    writes: Cell<usize>,
    flushes: Cell<usize>,
}

/// Accepts every byte and counts `write` and `flush` calls.
struct CountingWriter(Rc<Calls>);

impl Write for CountingWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.writes.set(self.0.writes.get() + 1);

        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flushes.set(self.0.flushes.get() + 1);

        Ok(())
    }
}

#[test]
fn execute_to_writer_does_not_flush() {
    Engine::configure(
        SapiConfig::new()
            .sapi_name("cli")
            .pretty_name("Command Line Interface"),
    )
    .expect("configure PHP CLI engine");
    Engine::start().expect("start PHP CLI engine");
    let cwd = std::env::current_dir().expect("working directory");
    let prepared = CommandAction::Inline {
        code: "echo 'one'; flush(); echo 'two'; flush(); echo 'three';".into(),
        arguments: Vec::new(),
    }
    .prepare(&cwd)
    .expect("prepare inline command");
    let calls = Rc::new(Calls::default());

    let result = prepared
        .execute_to_writer(CountingWriter(Rc::clone(&calls)))
        .expect("inline command runs");

    assert_eq!(result.exit_status(), 0);

    assert!(calls.writes.get() >= 3, "each chunk is written");
    assert_eq!(calls.flushes.get(), 0, "the caller's writer owns flushing");
}
