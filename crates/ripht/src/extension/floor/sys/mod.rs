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
//! adopt_std         a non-blocking duplicate of stdin, stdout, or stderr
//! std_reset         puts the standard streams back as the process inherited them
//! ```
//!
//! A reason string a call returns is the refusal value PHP reads. A Unix pair is an
//! AF_UNIX socketpair; a Windows pair is a verified loopback TCP connection. On
//! Windows `adopt_std` refuses `unsupported_platform`, so no standard stream is
//! ever a reactor handle there.

#[cfg(unix)]
pub(super) mod unix;
#[cfg(windows)]
mod windows;

/// The handle the reactor owns for each registered id.
#[cfg(unix)]
pub(super) type Owned = std::os::fd::OwnedFd;

/// The handle the reactor owns for each registered id.
#[cfg(windows)]
pub(super) type Owned = std::os::windows::io::OwnedSocket;

#[cfg(unix)]
pub(super) use unix::{
    adopt_std, connect_outcome, connect_tcp, pair, peer_closed, recv, send, shutdown_write,
    std_reset,
};
#[cfg(windows)]
pub(super) use windows::{
    adopt_std, connect_outcome, connect_tcp, pair, peer_closed, recv, send, shutdown_write,
    std_reset,
};
