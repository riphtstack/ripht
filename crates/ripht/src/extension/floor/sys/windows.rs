//! The Windows arm of the floor's platform seam. Every call refuses
//! `unsupported_platform`: [`pair`], [`connect_tcp`], and [`adopt_std`] mint no
//! handle, so the calls that act on one are never reached through the reactor.

use std::io;
use std::net::SocketAddr;
use std::os::windows::io::OwnedSocket;

use super::super::protocol::UNSUPPORTED_PLATFORM;

fn refused() -> String {
    UNSUPPORTED_PLATFORM.to_string()
}

fn refused_io() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, UNSUPPORTED_PLATFORM)
}

pub(crate) fn pair(
    _label: &str,
    _first_nonblocking: bool,
) -> Result<(OwnedSocket, OwnedSocket), String> {
    Err(refused())
}

pub(crate) fn connect_tcp(_addr: SocketAddr) -> Result<OwnedSocket, String> {
    Err(refused())
}

pub(crate) fn connect_outcome(_socket: &OwnedSocket) -> Result<(), String> {
    Err(refused())
}

pub(crate) fn recv(_socket: &OwnedSocket, _buffer: &mut [u8], _std: bool) -> io::Result<usize> {
    Err(refused_io())
}

pub(crate) fn send(_socket: &OwnedSocket, _bytes: &[u8], _std: bool) -> io::Result<usize> {
    Err(refused_io())
}

pub(crate) fn shutdown_write(_socket: &OwnedSocket) -> io::Result<()> {
    Err(refused_io())
}

/// Always `false`: no offload pair exists to have a closed caller.
pub(crate) fn peer_closed(_socket: &OwnedSocket) -> bool {
    false
}

pub(crate) fn adopt_std(_which: i32) -> Result<OwnedSocket, String> {
    Err(refused())
}

/// Nothing to restore: no standard stream is ever adopted.
pub(crate) fn std_reset() {}
