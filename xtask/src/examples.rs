//! Runs the examples of every crate, the way their readers do.

use std::io;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use cargo_metadata::MetadataCommand;

use super::release_check::{ServerProcess, exit_before, stdout, stop_server};
use super::{DynResult, workspace_root};

const EXAMPLE_DEADLINE: Duration = Duration::from_secs(120);

pub(crate) fn run() -> DynResult<()> {
    let workspace = workspace_root()?;
    let metadata = MetadataCommand::new()
        .current_dir(&workspace)
        .no_deps()
        .other_options(vec!["--locked".to_owned()])
        .exec()?;
    let programs = metadata.target_directory.join("debug/examples");
    let mut ran = 0;

    for package in &metadata.packages {
        let name = package.name.as_str();
        let examples: Vec<&str> = package
            .targets
            .iter()
            .filter(|target| target.is_example())
            .map(|target| target.name.as_str())
            .collect();
        if examples.is_empty() {
            continue;
        }
        let features: &[&str] = match name {
            "ripht" => &["--features", "full"],
            "ripht-php-sapi" => &["--features", "tracing"],
            _ => &[],
        };
        let built = Command::new("cargo")
            .current_dir(&workspace)
            .args(["build", "--locked", "--package", name, "--examples"])
            .args(features)
            .status()?;
        if !built.success() {
            return Err(io::Error::other(format!(
                "building {name}'s examples failed with {built}"
            ))
            .into());
        }

        for example in examples {
            // The first measures a release build. The second serves the app and the
            // installed PHP build its arguments name.
            if matches!(example, "alloc_overhead" | "serve_application") {
                continue;
            }

            println!("== {name}: {example}");
            let mut command = Command::new(programs.join(example));
            command.current_dir(&workspace).stdin(Stdio::null());
            let result = match example {
                "echo_host" => ensure_responds(
                    &mut command,
                    "http://127.0.0.1:9095/hello?x=1",
                    r#""path":"/hello""#,
                ),
                "php_host" => ensure_responds(
                    &mut command,
                    "http://127.0.0.1:9088/api/v1/users/getUser/2",
                    r#""argument": "2""#,
                ),
                "request_map" => {
                    let public = "crates/ripht/examples/project/public";
                    command.args([public, &format!("{public}/index.php")]);
                    ensure_ends(&mut command, EXAMPLE_DEADLINE)
                }
                _ => ensure_ends(&mut command, EXAMPLE_DEADLINE),
            };
            result.map_err(|error| format!("{name}'s example {example}: {error}"))?;
            ran += 1;
        }
    }

    println!("{ran} examples ran");
    Ok(())
}

/// Runs an example that ends by itself, with success.
fn ensure_ends(example: &mut Command, limit: Duration) -> DynResult<()> {
    let mut child = example.spawn()?;
    match exit_before(&mut child, Instant::now() + limit)? {
        Some(status) if status.success() => Ok(()),
        Some(status) => Err(io::Error::other(format!("ended with {status}")).into()),
        None => Err(io::Error::other(format!("did not end within {limit:?}")).into()),
    }
}

/// Starts an example that serves until Ctrl-C, and expects `text` in what `url` returns.
fn ensure_responds(example: &mut Command, url: &str, text: &str) -> DynResult<()> {
    let mut server = ServerProcess(example.spawn()?);
    let response = stdout(
        Command::new("curl")
            .args(["--fail", "--silent", "--show-error", "--max-time", "30"])
            .args(["--retry", "30", "--retry-delay", "1", "--retry-connrefused"])
            .arg(url),
    );
    let stopped = stop_server("it", &mut server.0, "INT");

    let response = response?;
    if !response.contains(text) {
        return Err(
            io::Error::other(format!("{url} returned {response:?}, without {text:?}")).into(),
        );
    }
    stopped
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    use super::*;

    fn shell(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    #[test]
    fn an_example_that_fails_or_never_ends_is_an_error() {
        let limit = Duration::from_secs(10);
        assert!(ensure_ends(&mut shell("exit 0"), limit).is_ok());

        let error = ensure_ends(&mut shell("exit 3"), limit)
            .unwrap_err()
            .to_string();
        assert!(error.contains("exit status: 3"), "{error}");

        let error = ensure_ends(&mut shell("exec sleep 30"), Duration::from_millis(200))
            .unwrap_err()
            .to_string();
        assert!(error.contains("did not end within 200ms"), "{error}");
    }

    #[test]
    fn a_server_must_respond_with_the_text_and_stop_on_ctrl_c() {
        let directory = tempfile::tempdir().unwrap();
        let ready = directory.path().join("ready");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let responded = ready.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                while fs::remove_file(&responded).is_err() {
                    thread::sleep(Duration::from_millis(5));
                }
                let mut stream = stream.unwrap();
                let _ = stream.read(&mut [0; 1024]).unwrap();
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello")
                    .unwrap();
            }
        });
        let server = |code: u8| {
            shell(&format!(
                "trap 'exit {code}' INT; : > '{}'; while :; do sleep 0.05; done",
                ready.display()
            ))
        };

        ensure_responds(&mut server(0), &url, "hello").unwrap();

        let error = ensure_responds(&mut server(0), &url, "goodbye").unwrap_err();
        assert!(error.to_string().contains(r#"returned "hello""#), "{error}");

        let error = ensure_responds(&mut server(4), &url, "hello").unwrap_err();
        assert!(error.to_string().contains("exit status: 4"), "{error}");
    }
}
