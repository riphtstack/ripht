//! Runs one test suite, and tells the programs Windows could not start from the tests that failed.

use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use super::{DynResult, workspace_root};

/// `STATUS_DLL_INIT_FAILED`: Windows gave up on starting the program, so it ran no test.
const NOT_STARTED: u32 = 0xc000_0142;

/// A program a test left behind can hold cargo's stderr open; its end is not awaited past this.
const LAST_LINES: Duration = Duration::from_secs(2);

#[derive(Debug, clap::Args)]
pub(crate) struct TestSuite {
    /// Arguments for `cargo test`.
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    arguments: Vec<OsString>,
}

/// Exits with 0xc0000142 when Windows started none of the programs that
/// failed, and with cargo's own code otherwise.
pub(crate) fn run(suite: TestSuite) -> DynResult<()> {
    let code = exit_code(
        Command::new("cargo")
            .current_dir(workspace_root()?)
            .args(["test", "--locked"])
            .args(suite.arguments)
            .args(["--", "--test-threads=1"]),
        io::stderr(),
    )?;
    std::process::exit(code);
}

fn exit_code(cargo: &mut Command, mut log: impl Write + Send + 'static) -> DynResult<i32> {
    let mut cargo = cargo.stderr(Stdio::piped()).spawn()?;
    let stderr = BufReader::new(cargo.stderr.take().expect("stderr is piped"));
    let (sender, lines) = mpsc::channel();
    thread::spawn(move || -> io::Result<()> {
        for line in stderr.split(b'\n') {
            let mut line = line?;
            line.push(b'\n');
            log.write_all(&line)?;
            let _ = sender.send(String::from_utf8_lossy(&line).into_owned());
        }
        Ok(())
    });

    let code = cargo.wait()?.code().unwrap_or(1);
    let deadline = Instant::now() + LAST_LINES;
    let not_started = format!("(exit code: {NOT_STARTED:#x}");
    let (mut failed, mut never_started) = (0, 0);
    while let Ok(line) = lines.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        failed += usize::from(line.contains(" failed, to rerun pass `"));
        never_started += usize::from(line.contains(&not_started));
    }

    Ok(if failed > 0 && failed == never_started {
        NOT_STARTED.cast_signed()
    } else {
        code
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    const FAILED: &str = "error: test failed, to rerun pass `-p ripht --test app_pool`";
    const EXITED_WITH_1: &str = r"  process didn't exit successfully: `D:\a\ripht\ripht\target\debug\deps\app_pool-441837a67841b843.exe --test-threads=1` (exit code: 1)";
    const DID_NOT_START: &str = r"  process didn't exit successfully: `D:\a\ripht\ripht\target\debug\deps\app_trace-b0f22f5d8d261e21.exe --test-threads=1` (exit code: 0xc0000142, STATUS_DLL_INIT_FAILED)";

    /// Exits with `code` after writing `lines` to stderr, as cargo does.
    fn cargo(lines: &[&str], code: i32) -> Command {
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                r#"code=$1; shift; printf '%s\n' "$@" >&2; exit "$code""#,
            ])
            .args(["cargo", &code.to_string()])
            .args(lines);
        command
    }

    #[test]
    fn only_a_suite_whose_failed_programs_never_started_exits_with_that_status() {
        let not_started = NOT_STARTED.cast_signed();
        for (lines, code, expected) in [
            (&[][..], 0, 0),
            (&[FAILED, DID_NOT_START], 101, not_started),
            (
                &[FAILED, DID_NOT_START, FAILED, DID_NOT_START],
                101,
                not_started,
            ),
            // Cargo names no exit code for a program whose tests failed.
            (&[FAILED], 101, 101),
            (&[FAILED, FAILED, DID_NOT_START], 101, 101),
            (&[FAILED, EXITED_WITH_1, FAILED, DID_NOT_START], 101, 101),
            (&["error: could not compile `ripht` (lib)"], 101, 101),
        ] {
            assert_eq!(
                exit_code(&mut cargo(lines, code), io::sink()).unwrap(),
                expected,
                "{lines:?}"
            );
        }
    }

    #[test]
    fn a_program_that_outlives_cargo_does_not_hold_the_suite() {
        let started = Instant::now();
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "sleep 20 >/dev/null & echo 'error: test failed' >&2; exit 101",
        ]);

        assert_eq!(exit_code(&mut command, io::sink()).unwrap(), 101);
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}
