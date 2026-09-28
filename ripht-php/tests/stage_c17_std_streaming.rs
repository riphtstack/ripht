//! C17 (#9) stage gate: std streaming — stdin/stdout/stderr registered as opaque
//! reactor handles so `Io` works over them non-blocking + backpressured. Unlike the
//! other gates this one drives the child's std streams directly: it FEEDS stdin, reads
//! the marker off the child's real stdout, and reads the 256 KiB backpressure payload
//! off the child's real stderr — proving bytes traversed the reactor to genuine std
//! descriptors, not a buffer.
//!
//! Backpressure park is forced on a REAL std pipe (not a fixture socketpair): the gate
//! deliberately DELAYS draining stderr, so the child's 256 KiB writeAll fills the pipe
//! and HARD-blocks on writable while its ticker fiber advances. That the writer cannot
//! progress until the drain makes the park deterministic, not timing-luck.
//!
//! Run serially with the rest of the suite: `cargo test -- --test-threads=1`.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

const STDIN_INPUT: &[u8] = b"C17-STDIN-INPUT-bytes";
const STDOUT_MARKER: &[u8] = b"C17-STDOUT-MARKER;";
const ERR_BEGIN: &[u8] = b"C17-ERR-BEGIN\n";
const ERR_END: &[u8] = b"\nC17-ERR-END";
const PAYLOAD_LEN: usize = 262144;

/// The payload the child writes to stderr, regenerated for a byte-exact compare:
/// `(i % 251)`, matching the PHP `chr($i % 251)` pattern.
fn expected_payload() -> Vec<u8> {
    (0..PAYLOAD_LEN).map(|i| (i % 251) as u8).collect()
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[test]
fn c17_std_streaming_all_cases_green() {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("php/tests/c17_std_streaming.php");
    let mut child = Command::new(env!("CARGO_BIN_EXE_run_php"))
        .arg(&script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn run_php host");

    // Feed stdin and close it, so the child's Io::read(Std::in()) reads the exact bytes
    // then observes EOF.
    {
        let mut stdin = child.stdin.take().expect("child stdin");
        stdin.write_all(STDIN_INPUT).expect("write child stdin");
    }

    // Drain stdout on a thread so the small marker + result never block the child while
    // we deliberately delay draining stderr.
    let mut stdout_pipe = child.stdout.take().expect("child stdout");
    let stdout_reader = thread::spawn(move || {
        let mut buffer = Vec::new();
        stdout_pipe
            .read_to_end(&mut buffer)
            .expect("read child stdout");
        buffer
    });

    // Hold stderr unread long enough that the 256 KiB writeAll fills the pipe and parks
    // on writable while the ticker advances. The writer is hard-blocked on the full pipe
    // for this whole window, so the park is deterministic.
    thread::sleep(Duration::from_millis(150));
    let mut stderr_pipe = child.stderr.take().expect("child stderr");
    let mut stderr = Vec::new();
    stderr_pipe
        .read_to_end(&mut stderr)
        .expect("read child stderr");

    let stdout = stdout_reader.join().expect("join stdout reader");
    let status = child.wait().expect("wait child");

    let stdout_str = String::from_utf8_lossy(&stdout);
    assert!(
        status.success(),
        "run_php exited non-zero: status={:?}\nstdout={stdout_str}\nstderr_len={}",
        status.code(),
        stderr.len(),
    );

    // stdout write path: the marker went through the reactor to the real stdout.
    assert!(
        find(&stdout, STDOUT_MARKER).is_some(),
        "stdout is missing the marker written over Std::out():\n{stdout_str}",
    );
    // stdin read path: the child read back exactly the bytes the gate fed.
    assert!(
        stdout_str.contains("C17-STDIN-OK"),
        "the child did not read the exact stdin bytes:\n{stdout_str}",
    );
    // Backpressure park: the ticker advanced while the stderr writeAll was parked.
    assert!(
        stdout_str.contains("C17-BACKPRESSURE-PARKED"),
        "the ticker did not advance during the parked stderr write:\n{stdout_str}",
    );
    assert!(
        stdout_str.contains("\"ok\": true"),
        "c17 stage reported failures:\n{stdout_str}",
    );

    // stderr write path + integrity: the framed 256 KiB payload arrived byte-exact.
    let begin = find(&stderr, ERR_BEGIN).expect("stderr BEGIN sentinel present");
    let payload_start = begin + ERR_BEGIN.len();
    let end = find(&stderr[payload_start..], ERR_END).expect("stderr END sentinel present")
        + payload_start;
    let payload = &stderr[payload_start..end];
    assert_eq!(
        payload.len(),
        PAYLOAD_LEN,
        "stderr payload is the full 256 KiB"
    );
    assert_eq!(
        payload,
        expected_payload().as_slice(),
        "stderr payload arrived byte-exact through the reactor to the real stderr",
    );
}
