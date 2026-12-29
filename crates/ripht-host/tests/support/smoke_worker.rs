//! The program that stands in for a PHP worker.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;

use ripht_host::WorkerCommand;

/// A worker that behaves as `mode` says and writes its events beside `marker`.
pub fn smoke_worker(mode: &str, marker: &Path) -> WorkerCommand {
    static FIRST_RUN: Once = Once::new();
    let program = env!("CARGO_BIN_EXE_ripht-host-smoke");

    // macOS checks a new executable on its first run, which can outlast a start limit.
    FIRST_RUN.call_once(|| {
        Command::new(program)
            .output()
            .expect("run the smoke program");
    });

    WorkerCommand::new(PathBuf::from(program))
        .expect("absolute smoke command")
        .arg("--worker")
        .arg(mode)
        .arg(marker.as_os_str())
}
