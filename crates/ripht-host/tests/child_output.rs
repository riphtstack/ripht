#![cfg(unix)]

use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::thread;
use std::time::{Duration, Instant};

use ripht_host::child_output::{
    CancelSignal, OutputWait, ThreadWait, set_nonblocking, wait_for_output, wait_for_threads,
};

#[test]
fn preserves_binary_partial_output_until_eof() {
    let (mut source, mut child) = UnixStream::pair().expect("open child-output fixture");
    set_nonblocking(&source).expect("make source abandonable");
    let cancel = CancelSignal::open().expect("open cancellation");
    let watch = cancel.watch().expect("watch cancellation");

    child
        .write_all(&[b'p', b'a', b'r', 0, 0xff])
        .expect("write binary partial output");
    drop(child);

    assert_eq!(
        wait_for_output(&source, &watch).unwrap(),
        OutputWait::Readable
    );

    let mut bytes = Vec::new();
    source.read_to_end(&mut bytes).expect("read through EOF");
    assert_eq!(bytes, [b'p', b'a', b'r', 0, 0xff]);
}

#[test]
fn cancellation_is_durable_coalesced_and_wins_over_output() {
    let (source, mut child) = UnixStream::pair().expect("open child-output fixture");
    set_nonblocking(&source).expect("make source abandonable");
    let cancel = CancelSignal::open().expect("open cancellation");

    cancel.signal().expect("signal cancellation");
    cancel.signal().expect("coalesce cancellation");
    let watch = cancel.watch().expect("watch after cancellation");
    child
        .write_all(b"pending")
        .expect("make output readable too");

    assert_eq!(
        wait_for_output(&source, &watch).unwrap(),
        OutputWait::Canceled
    );
}

#[test]
fn dropping_cancellation_wakes_a_parked_reader() {
    let (source, _child) = UnixStream::pair().expect("open child-output fixture");
    set_nonblocking(&source).expect("make source abandonable");
    let cancel = CancelSignal::open().expect("open cancellation");
    let watch = cancel.watch().expect("watch cancellation");

    let reader = thread::spawn(move || wait_for_output(&source, &watch));
    drop(cancel);

    assert_eq!(reader.join().unwrap().unwrap(), OutputWait::Canceled);
}

#[test]
fn cancellation_descriptors_are_close_on_exec() {
    let cancel = CancelSignal::open().expect("open cancellation");
    let watch = cancel.watch().expect("watch cancellation");

    // SAFETY: the watch owns this live descriptor for the duration of `F_GETFD`.
    let flags = unsafe { libc::fcntl(watch.as_raw_fd(), libc::F_GETFD) };
    assert_ne!(flags, -1);
    assert_ne!(flags & libc::FD_CLOEXEC, 0);
}

#[test]
fn thread_wait_reports_completion_and_deadline_separately() {
    let finished = thread::spawn(|| {});
    assert_eq!(
        wait_for_threads(
            std::slice::from_ref(&finished),
            Instant::now() + Duration::from_secs(1)
        ),
        ThreadWait::Finished
    );
    finished.join().unwrap();

    let active = thread::spawn(|| thread::sleep(Duration::from_millis(100)));
    assert_eq!(
        wait_for_threads(std::slice::from_ref(&active), Instant::now()),
        ThreadWait::DeadlineExceeded
    );
    active.join().unwrap();

    let bounded = thread::spawn(thread::park);
    let started = Instant::now();

    assert_eq!(
        wait_for_threads(
            std::slice::from_ref(&bounded),
            started + Duration::from_millis(1)
        ),
        ThreadWait::DeadlineExceeded
    );

    bounded.thread().unpark();
    bounded.join().unwrap();

    assert!(started.elapsed() < Duration::from_millis(10));
}
