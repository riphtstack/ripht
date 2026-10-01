//! How the session's reader and writer wait on a quiet socket, which is the one place the platforms
//! differ.
//!
//! Both loops tick: the writer to notice the session closing while PHP is not reading, the reader to
//! re-read a socket whose half-close a blocked `recv` can miss on macOS. On Unix the tick is the
//! socket's own send and receive timeout, so a read or write returns `WouldBlock` once a tick passes
//! and the idle waits do nothing.
//!
//! Windows sets no socket timeout at all. A send that `SO_SNDTIMEO` interrupts reports `WSAETIMEDOUT`
//! after its whole buffer has reached the peer, so resuming from the reported offset would send those
//! bytes twice. The socket is non-blocking instead: a write returns exactly what it took, and a read or
//! write that finds nothing waits in `WSAPoll` for one tick. Any nonzero `revents` — `POLLHUP` or
//! `POLLERR` alone included — falls through to the next read or write, which returns the data, `Ok(0)`,
//! or the reset.

use std::io;

use super::SessionSocket;

/// Sets `socket` up for the session's loops: blocking, with the [`super::WRITE_TICK`] send timeout and
/// the [`super::READ_TICK`] receive timeout.
#[cfg(unix)]
pub(super) fn prepare(socket: &SessionSocket) -> io::Result<()> {
    socket.set_nonblocking(false)?;
    socket.set_write_timeout(Some(super::WRITE_TICK))?;
    socket.set_read_timeout(Some(super::READ_TICK))
}

/// Sets `socket` up for the session's loops: non-blocking, with no socket timeout.
#[cfg(windows)]
pub(super) fn prepare(socket: &SessionSocket) -> io::Result<()> {
    socket.set_nonblocking(true)
}

/// Waits after a read found nothing. The receive timeout already waited, so this returns at once.
#[cfg(unix)]
pub(super) fn idle_read(_socket: &SessionSocket) {}

/// Waits after a read found nothing, until `socket` is readable or [`super::READ_TICK`] passes.
#[cfg(windows)]
pub(super) fn idle_read(socket: &SessionSocket) {
    use windows_sys::Win32::Networking::WinSock::{POLLRDBAND, POLLRDNORM};

    windows::poll(socket, POLLRDNORM | POLLRDBAND, super::READ_TICK);
}

/// Waits after a write took nothing. The send timeout already waited, so this returns at once.
#[cfg(unix)]
pub(super) fn idle_write(_socket: &SessionSocket) {}

/// Waits after a write took nothing, until `socket` is writable or [`super::WRITE_TICK`] passes.
#[cfg(windows)]
pub(super) fn idle_write(socket: &SessionSocket) {
    use windows_sys::Win32::Networking::WinSock::POLLWRNORM;

    windows::poll(socket, POLLWRNORM, super::WRITE_TICK);
}

#[cfg(windows)]
mod windows {
    use std::os::windows::io::AsRawSocket;
    use std::time::Duration;

    use windows_sys::Win32::Networking::WinSock::{
        SOCKET, WSAPOLL_EVENT_FLAGS, WSAPOLLFD, WSAPoll,
    };

    use super::SessionSocket;

    /// Waits until `socket` reports any of `events`, a hang-up, or an error, or until `tick` passes.
    ///
    /// The result is not inspected: whatever woke the wait, or a failed wait, the caller's next read or
    /// write reports the socket's real state. The system timer rounds the wait up, to about 16, 63 and
    /// 111 ms for 10, 50 and 100 ms.
    pub(super) fn poll(socket: &SessionSocket, events: WSAPOLL_EVENT_FLAGS, tick: Duration) {
        let mut probe = WSAPOLLFD {
            fd: socket.as_raw_socket() as SOCKET,
            events,
            revents: 0,
        };
        let timeout = i32::try_from(tick.as_millis()).unwrap_or(i32::MAX);

        // SAFETY: `probe` is one valid `WSAPOLLFD` naming a socket `socket` keeps open for the call,
        // and the count is 1. `WSAPoll` writes only `probe.revents`.
        let _ = unsafe { WSAPoll(&raw mut probe, 1, timeout) };
    }
}
