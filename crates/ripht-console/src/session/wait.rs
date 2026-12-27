//! Event-driven socket readiness waits with explicit cross-thread wakeups.
//!
//! The console session's reader and writer threads run non-blocking I/O on
//! [`SessionSocket`] and block in [`SocketWait::wait`] until the socket becomes
//! readable/writable, a closing deadline expires, or [`SocketWaker::wake`]
//! interrupts the wait during teardown (using `select` + a `UnixStream`
//! self-pipe on Unix, and `WSAPoll` + a loopback `TcpStream` pair on Windows).

use std::io;
use std::time::Instant;

use super::SessionSocket;

/// Which socket readiness direction a [`SocketWait`] monitors.
#[derive(Clone, Copy)]
pub(super) enum Interest {
    Read,
    Write,
}

/// Thread-safe handle that wakes a blocked [`SocketWait::wait`] call.
#[derive(Clone)]
pub(super) struct SocketWaker(platform::Waker);

impl SocketWaker {
    /// Signals the paired [`SocketWait`] to return promptly.
    pub(super) fn wake(&self) {
        let _ = self.0.wake();
    }
}

/// Per-thread readiness waiter paired with an internal wake socket.
pub(super) struct SocketWait(platform::Wait);

impl SocketWait {
    /// Creates a readiness waiter and its matching [`SocketWaker`] for
    /// `interest`.
    pub(super) fn new(
        socket: &SessionSocket,
        interest: Interest,
    ) -> io::Result<(Self, SocketWaker)> {
        let (wait, waker) = platform::Wait::new(socket, interest)?;

        Ok((Self(wait), SocketWaker(waker)))
    }

    /// Blocks until `socket` is ready for the configured [`Interest`],
    /// [`SocketWaker::wake`] fires, or `deadline` elapses.
    pub(super) fn wait(
        &mut self,
        socket: &SessionSocket,
        deadline: Option<Instant>,
    ) -> io::Result<()> {
        self.0.wait(socket, deadline)
    }
}

/// Switches `socket` into non-blocking mode for event-driven session I/O.
pub(super) fn prepare(socket: &SessionSocket) -> io::Result<()> {
    socket.set_nonblocking(true)
}

#[cfg(unix)]
mod platform {
    use std::io::{self, Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use std::time::Instant;

    use rustix::event::{
        FdSetElement, FdSetIter, Timespec, fd_set_insert, fd_set_num_elements, select,
    };

    use super::{Interest, SessionSocket};

    #[derive(Clone)]
    pub(super) struct Waker(Arc<UnixStream>);

    impl Waker {
        pub(super) fn wake(&self) -> io::Result<()> {
            let mut writer = self.0.as_ref();
            match writer.write(&[1]) {
                Ok(_) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(()),
                Err(error) => Err(error),
            }
        }
    }

    pub(super) struct Wait {
        wake: UnixStream,
        interest: Interest,
    }

    impl Wait {
        pub(super) fn new(
            _socket: &SessionSocket,
            interest: Interest,
        ) -> io::Result<(Self, Waker)> {
            let (wake, signal) = UnixStream::pair()?;
            wake.set_nonblocking(true)?;
            signal.set_nonblocking(true)?;
            Ok((Self { wake, interest }, Waker(Arc::new(signal))))
        }

        pub(super) fn wait(
            &mut self,
            socket: &SessionSocket,
            deadline: Option<Instant>,
        ) -> io::Result<()> {
            let socket_fd = socket.as_raw_fd();
            let wake_fd = self.wake.as_raw_fd();
            let nfds = socket_fd.max(wake_fd) + 1;
            let elements = fd_set_num_elements(2, nfds);
            let mut read = vec![FdSetElement::default(); elements];
            let mut write = vec![FdSetElement::default(); elements];
            fd_set_insert(&mut read, wake_fd);
            match self.interest {
                Interest::Read => fd_set_insert(&mut read, socket_fd),
                Interest::Write => fd_set_insert(&mut write, socket_fd),
            }
            let timeout = deadline
                .map(|deadline| deadline.saturating_duration_since(Instant::now()))
                .map(Timespec::try_from)
                .transpose()
                .map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "socket wait deadline is too large",
                    )
                })?;
            // SAFETY: both descriptors remain owned and open for the call, and
            // the sets were sized from the greatest descriptor plus one.
            let selected = unsafe {
                select(
                    nfds,
                    Some(&mut read),
                    matches!(self.interest, Interest::Write).then_some(write.as_mut_slice()),
                    None,
                    timeout.as_ref(),
                )
            };
            if let Err(error) = selected {
                let error = io::Error::from(error);
                if error.kind() == io::ErrorKind::Interrupted {
                    return Ok(());
                }
                return Err(error);
            }
            if FdSetIter::new(&read).any(|fd| fd == wake_fd) {
                let mut bytes = [0_u8; 64];
                loop {
                    match self.wake.read(&mut bytes) {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                        Err(error) => return Err(error),
                    }
                }
            }

            Ok(())
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    use std::time::{Duration, Instant};

    use super::{Interest, SocketWait, prepare};

    fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("loopback listener");
        let peer = TcpStream::connect(listener.local_addr().expect("listener address"))
            .expect("peer connects");
        let (endpoint, _) = listener.accept().expect("endpoint accepts");

        (peer, endpoint)
    }

    #[test]
    fn reader_wait_survives_a_writer_wait_for_the_same_socket() {
        let (mut peer, endpoint) = pair();
        prepare(&endpoint).expect("endpoint is non-blocking");
        let mut reader = endpoint.try_clone().expect("reader socket");
        let writer = endpoint.try_clone().expect("writer socket");
        let (mut reader_wait, _reader_wake) =
            SocketWait::new(&reader, Interest::Read).expect("reader wait");
        let (_writer_wait, _writer_wake) =
            SocketWait::new(&writer, Interest::Write).expect("writer wait");

        peer.write_all(&[7]).expect("peer writes");
        let started = Instant::now();
        reader_wait
            .wait(&reader, Some(started + Duration::from_secs(2)))
            .expect("reader wakes");

        assert!(
            started.elapsed() < Duration::from_secs(1),
            "reader wait slept until its deadline"
        );
        let mut byte = [0_u8; 1];
        reader.read_exact(&mut byte).expect("reader reads");
        assert_eq!(byte, [7]);
    }
}

#[cfg(windows)]
mod platform {
    use std::io::{self, Read, Write};
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    use std::os::windows::io::AsRawSocket;
    use std::sync::Arc;
    use std::time::Instant;

    use windows_sys::Win32::Networking::WinSock::{
        POLLRDBAND, POLLRDNORM, POLLWRNORM, SOCKET, SOCKET_ERROR, WSAPOLL_EVENT_FLAGS, WSAPOLLFD,
        WSAPoll,
    };

    use super::{Interest, SessionSocket};

    #[derive(Clone)]
    pub(super) struct Waker(Arc<TcpStream>);

    impl Waker {
        pub(super) fn wake(&self) -> io::Result<()> {
            let mut signal = self.0.as_ref();
            match signal.write(&[1]) {
                Ok(_) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(()),
                Err(error) => Err(error),
            }
        }
    }

    pub(super) struct Wait {
        wake: TcpStream,
        interest: Interest,
    }

    impl Wait {
        pub(super) fn new(
            _socket: &SessionSocket,
            interest: Interest,
        ) -> io::Result<(Self, Waker)> {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            let signal = TcpStream::connect(listener.local_addr()?)?;
            let (wake, _) = listener.accept()?;
            wake.set_nonblocking(true)?;
            signal.set_nonblocking(true)?;
            let signal = Arc::new(signal);

            Ok((Self { wake, interest }, Waker(signal)))
        }

        pub(super) fn wait(
            &mut self,
            socket: &SessionSocket,
            deadline: Option<Instant>,
        ) -> io::Result<()> {
            let events: WSAPOLL_EVENT_FLAGS = match self.interest {
                Interest::Read => POLLRDNORM | POLLRDBAND,
                Interest::Write => POLLWRNORM,
            };
            let mut probes = [
                WSAPOLLFD {
                    fd: socket.as_raw_socket() as SOCKET,
                    events,
                    revents: 0,
                },
                WSAPOLLFD {
                    fd: self.wake.as_raw_socket() as SOCKET,
                    events: POLLRDNORM | POLLRDBAND,
                    revents: 0,
                },
            ];
            let timeout = deadline.map_or(-1, |deadline| {
                i32::try_from(
                    deadline
                        .saturating_duration_since(Instant::now())
                        .as_millis()
                        .saturating_add(1),
                )
                .unwrap_or(i32::MAX)
            });
            // SAFETY: both entries name live sockets, and `probes` is writable for both entries.
            let ready = unsafe { WSAPoll(probes.as_mut_ptr(), probes.len() as u32, timeout) };
            if ready == SOCKET_ERROR {
                return Err(io::Error::last_os_error());
            }

            if probes[1].revents != 0 {
                let mut bytes = [0_u8; 64];
                loop {
                    match self.wake.read(&mut bytes) {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                        Err(error) => return Err(error),
                    }
                }
            }

            Ok(())
        }
    }
}
