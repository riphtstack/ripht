//! OS-specific socket, standard-stream, and thread-signal wrappers used by the
//! runtime floor's reactor, duplex endpoints, and offload pool.
//!
//! ```text
//! Owned             OwnedFd on Unix, OwnedSocket on Windows
//! pair              connected non-inheritable stream pair (AF_UNIX / loopback TCP)
//! connect_tcp       non-blocking outbound TCP connect
//! connect_outcome   pending SO_ERROR result after writable readiness
//! recv / send       single non-blocking or blocking read/write (std marks stdio handles)
//! wait_readable     wait in poll until a deadline (Unix)
//! wait_for_data     wait in poll before a blocking socket read (macOS)
//! shutdown_write    half-close socket write direction
//! peer_closed       non-blocking check for remote hang-up
//! adopt_std         wrap stdin/stdout/stderr as a pollable non-blocking handle
//! std_reset         restore inherited standard-stream flags or drain Windows relays
//! std_barrier       (Windows) wait for output relay to flush accepted bytes
//! spawn_masked      spawn a thread blocking asynchronous signals (Unix)
//! ```
//!
//! Error strings returned here surface directly as PHP refusal reasons. On
//! Windows, standard streams are bridged through loopback relay threads in
//! `windows_std`.

#[cfg(unix)]
pub(super) mod unix;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
mod windows_std;

/// The handle the reactor owns for each registered id.
#[cfg(unix)]
pub(super) type Owned = std::os::fd::OwnedFd;

/// The handle the reactor owns for each registered id.
#[cfg(windows)]
pub(super) type Owned = std::os::windows::io::OwnedSocket;

#[cfg(unix)]
pub(super) use unix::{
    adopt_std, connect_outcome, connect_tcp, pair, peer_closed, recv, send, shutdown_write,
    spawn_masked, std_reset,
};
#[cfg(windows)]
pub(super) use windows::{
    connect_outcome, connect_tcp, pair, peer_closed, recv, send, shutdown_write, spawn_masked,
};
#[cfg(windows)]
pub(super) use windows_std::{adopt_std, std_barrier, std_reset};
