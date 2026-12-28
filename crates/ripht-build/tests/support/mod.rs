//! The temporary directory, the recipe source and the child process shared by
//! the `ripht-build` integration tests.

#![allow(
    dead_code,
    reason = "each test binary that includes this module uses a subset of it"
)]

use std::fs;
use std::io::{self, BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use ripht_build::RuntimeRecipe;

/// A temporary directory removed on drop, even after it held read-only content.
///
/// A published generation is read-only, so a plain removal fails on it. Drop
/// restores owner access to the whole tree, removes it, and panics with the path
/// when that fails. It reports the path on stderr instead when the thread is
/// already panicking, and on Windows, where another program can hold a file.
pub struct TestDirectory(PathBuf);

impl TestDirectory {
    /// A new directory under the system temporary directory, named after `label`.
    pub fn new(label: &str) -> Self {
        let directory = tempfile::Builder::new()
            .prefix(&format!("ripht-build-{label}-"))
            .tempdir()
            .unwrap();

        Self(directory.keep())
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn join(&self, relative: &str) -> PathBuf {
        self.0.join(relative)
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let Err(error) = make_tree_writable(&self.0).and_then(|()| fs::remove_dir_all(&self.0))
        else {
            return;
        };
        let leak = format!(
            "temporary directory {} was not removed: {error}",
            self.0.display()
        );

        if thread::panicking() || cfg!(windows) {
            eprintln!("{leak}");
        } else {
            panic!("{leak}");
        }
    }
}

/// Gives the owner access to change and remove `path` and everything under it,
/// leaving symlinks and their targets alone.
pub fn make_tree_writable(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;

    if metadata.file_type().is_symlink() {
        return Ok(());
    }

    let mut permissions = metadata.permissions();

    #[cfg(unix)]
    permissions.set_mode(permissions.mode() | if metadata.is_dir() { 0o700 } else { 0o600 });
    #[cfg(windows)]
    #[expect(
        clippy::permissions_set_readonly_false,
        reason = "the test removes the frozen tree it published"
    )]
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions)?;

    if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            make_tree_writable(&entry?.path())?;
        }
    }

    Ok(())
}

/// `recipe` with the source archive of `artifact` pinned, as a recipe file pins it.
pub fn with_source(
    recipe: &RuntimeRecipe,
    artifact: &str,
    location: &str,
    sha256: &str,
) -> RuntimeRecipe {
    let mut json = serde_json::to_value(recipe).unwrap();
    json["source_overrides"][artifact] =
        serde_json::json!({ "location": location, "sha256": sha256 });

    RuntimeRecipe::from_json(&json.to_string()).unwrap()
}

/// How long a child process may take to answer before its test fails.
const REPLY_DEADLINE: Duration = Duration::from_secs(30);

/// Starts every line a child process answers with.
const REPLY: &str = "fixture: ";

/// Answers the test that started this process.
pub fn reply(text: &str) {
    println!("{REPLY}{text}");
}

/// A test binary running one ignored test, driven over its standard input and
/// output. Dropping it kills the process.
pub struct ChildTest {
    child: Child,
    input: ChildStdin,
    replies: Receiver<String>,
}

impl ChildTest {
    pub fn start(program: &Path, test: &str, variables: &[(&str, &Path)]) -> Self {
        let mut child = Command::new(program)
            .args([
                "--exact",
                test,
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .envs(variables.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let (sender, replies) = mpsc::channel();
        thread::spawn(move || {
            for line in output.lines().map_while(Result::ok) {
                // libtest's `test <name> ... ` shares the first reply's line.
                if let Some((_, reply)) = line.split_once(REPLY)
                    && sender.send(reply.trim().to_owned()).is_err()
                {
                    return;
                }
            }
        });

        Self {
            child,
            input,
            replies,
        }
    }

    pub fn send(&mut self, request: &str) {
        writeln!(self.input, "{request}").unwrap();
        self.input.flush().unwrap();
    }

    pub fn ask(&mut self, request: &str) -> String {
        self.send(request);
        self.next_reply()
    }

    pub fn next_reply(&self) -> String {
        match self.replies.recv_timeout(REPLY_DEADLINE) {
            Ok(reply) => reply,
            Err(RecvTimeoutError::Timeout) => {
                panic!("the child process gave no reply within {REPLY_DEADLINE:?}")
            }
            Err(RecvTimeoutError::Disconnected) => panic!("the child process exited"),
        }
    }

    /// The reply that arrives within `wait`, if one does.
    pub fn reply_within(&self, wait: Duration) -> Option<String> {
        self.replies.recv_timeout(wait).ok()
    }

    /// Kills the process where it stands.
    pub fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }

    /// Waits for the process to end by itself.
    pub fn finish(mut self) {
        let deadline = Instant::now() + REPLY_DEADLINE;

        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "the child process failed: {status}");
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("the child process did not exit within {REPLY_DEADLINE:?}");
    }
}

impl Drop for ChildTest {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
