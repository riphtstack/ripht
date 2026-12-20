//! The floor's platform seam: every socket, standard-stream, and descriptor call
//! the reactor and the offload pool make, over one owned handle type.
//!
//! ```text
//! Owned             OwnedFd on Unix, OwnedSocket on Windows
//! pair              a connected stream pair, neither end inheritable
//! connect_tcp       a non-blocking outbound connect, possibly still in flight
//! connect_outcome   how that connect ended, read after a writable wake
//! recv · send       one read or one write; `std` marks a standard-stream handle
//! shutdown_write    half-closes a socket's write side
//! peer_closed       whether the other end hung up, without blocking
//! adopt_std         stdin, stdout, or stderr as a non-blocking handle
//! std_reset         puts the standard streams back as the process inherited them
//! std_barrier       Windows: waits until a relay delivered what it accepted
//! spawn_masked      starts a thread that blocks every signal but the synchronous faults
//! ```
//!
//! A reason string a call returns is the refusal value PHP reads. A Unix pair is an
//! AF_UNIX socketpair; a Windows pair is a verified loopback TCP connection. A Unix
//! standard-stream handle is a non-blocking duplicate of the descriptor; a Windows
//! one is a pair end whose other end a relay thread bridges to the stream
//! (`windows_std`).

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
