//! The temporary directory, the host target, the recipe source, the static
//! archives and the child process shared by the `ripht-build` integration tests.

#![allow(
    dead_code,
    reason = "each test binary that includes this module uses a subset of it"
)]

use std::fs;
use std::io::{self, BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use ripht_build::RuntimeRecipe;
use sha2::{Digest, Sha256};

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

pub fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn target_environment() -> &'static str {
    if cfg!(target_env = "musl") {
        "musl"
    } else if cfg!(target_env = "gnu") {
        "gnu"
    } else {
        ""
    }
}

/// The host's target triple, and static-php-cli's name for its platform.
pub fn host() -> (&'static str, &'static str) {
    match (
        std::env::consts::ARCH,
        std::env::consts::OS,
        target_environment(),
    ) {
        ("aarch64", "macos", _) => ("aarch64-apple-darwin", "macos-aarch64"),
        ("x86_64", "macos", _) => ("x86_64-apple-darwin", "macos-x86_64"),
        ("aarch64", "linux", "musl") => ("aarch64-unknown-linux-musl", "linux-aarch64"),
        ("x86_64", "linux", "musl") => ("x86_64-unknown-linux-musl", "linux-x86_64"),
        ("aarch64", "linux", _) => ("aarch64-unknown-linux-gnu", "linux-aarch64"),
        ("x86_64", "linux", _) => ("x86_64-unknown-linux-gnu", "linux-x86_64"),
        ("x86_64", "windows", _) => ("x86_64-pc-windows-msvc", "windows-x86_64"),
        _ => panic!("unsupported test target"),
    }
}

/// Writes a static archive holding a one-byte object for each of `members`.
pub fn write_archive(path: &Path, members: &[&str]) {
    let members = members
        .iter()
        .map(|member| (*member, b"x".to_vec()))
        .collect::<Vec<_>>();

    write_archive_members(path, &members);
}

/// Writes a GNU archive; a name past 15 bytes goes in the `//` name table.
pub fn write_archive_members(path: &Path, members: &[(&str, Vec<u8>)]) {
    let mut names = Vec::new();
    let mut headers = Vec::new();

    for (member, _) in members {
        if member.len() > 15 {
            headers.push(format!("/{}", names.len()));
            names.extend_from_slice(format!("{member}/\n").as_bytes());
        } else {
            headers.push(format!("{member}/"));
        }
    }

    let mut archive = fs::File::create(path).unwrap();
    archive.write_all(b"!<arch>\n").unwrap();

    if !names.is_empty() {
        write_member(&mut archive, "//", &names);
    }

    for (header, (_, body)) in headers.iter().zip(members) {
        write_member(&mut archive, header, body);
    }
}

pub fn write_member(archive: &mut fs::File, name: &str, body: &[u8]) {
    let header = format!(
        "{name:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
        "0",
        "0",
        "0",
        "100644",
        body.len()
    );

    assert_eq!(header.len(), 60);
    archive.write_all(header.as_bytes()).unwrap();
    archive.write_all(body).unwrap();

    if !body.len().is_multiple_of(2) {
        archive.write_all(b"\n").unwrap();
    }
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
        self.reply_within(REPLY_DEADLINE)
            .unwrap_or_else(|| panic!("the child process gave no reply within {REPLY_DEADLINE:?}"))
    }

    /// The reply that arrives within `wait`, if one does. Panics when the child
    /// process ended, because none can arrive then.
    pub fn reply_within(&self, wait: Duration) -> Option<String> {
        match self.replies.recv_timeout(wait) {
            Ok(reply) => Some(reply),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => panic!("the child process exited"),
        }
    }

    /// Kills the process where it stands.
    pub fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }

    /// Waits for the process to end by itself, without a failure.
    pub fn finish(self) {
        let status = self.wait();

        assert!(status.success(), "the child process failed: {status}");
    }

    /// Waits for the process to end by itself.
    pub fn wait(mut self) -> ExitStatus {
        let deadline = Instant::now() + REPLY_DEADLINE;

        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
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
