//! Private Unix datagram channel for reporting fatal child errors back to a
//! supervisor process.
//!
//! When a supervised child (or one of its forked workers) hits an unrecoverable
//! error and needs the host to shut down its process tree immediately, stdout
//! or an RPC queue might be blocked or full. This module creates a dedicated,
//! token-authenticated Unix datagram socket in a private `0700` temporary
//! directory for a single service run:
//!
//! 1. **Supervisor** calls [`FailureListener::bind`] before spawning the child
//!    and passes [`FailureListener::credentials`] into the child's startup
//!    environment, then converts the listener into a Tokio [`FailureReceiver`]
//!    with [`FailureListener::into_async`].
//! 2. **Child** restores [`FailureCredentials::from_transport`] before forking
//!    and connects once with [`FailureSender::connect`], sharing the immutable
//!    sender across forked descendants.
//! 3. Any child process can call [`FailureSender::report`] with a nonzero
//!    error code without allocating, locking, or blocking.
//!
//! Fail-closed rule: every datagram received on [`FailureReceiver`] triggers
//! shutdown — valid packets return [`FailureNotice::Reported`], and any
//! malformed, truncated, oversized, or wrong-token packet returns
//! [`FailureNotice::IntegrityFailure`]. Because even an unauthenticated packet
//! triggers shutdown, a full socket buffer ([`FailureDelivery::AlreadyPending`])
//! guarantees the supervisor will still see a failure.
//!
//! # Example
//!
//! ```rust,no_run
//! use std::num::NonZeroU64;
//! use ripht_host::process::failure_conduit::{
//!     FailureListener, FailureNotice, FailureSender,
//! };
//!
//! # async fn example() -> std::io::Result<()> {
//! let listener = FailureListener::bind(NonZeroU64::new(1).unwrap())?;
//! let sender = FailureSender::connect(listener.credentials())?;
//! let receiver = listener.into_async()?;
//!
//! sender.report(42)?;
//! assert_eq!(receiver.receive().await?, FailureNotice::Reported(42));
//! # Ok(())
//! # }
//! ```

use std::fmt;
use std::io;
use std::num::NonZeroU64;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};

use tempfile::TempDir;

const MAGIC: [u8; 8] = *b"RIPHTF01";
const TOKEN_BYTES: usize = 32;
const PACKET_BYTES: usize = MAGIC.len() + 8 + TOKEN_BYTES + 1;

/// Socket path, service run ID, and 32-byte authentication token needed by
/// a child process to connect a [`FailureSender`].
///
/// [`fmt::Debug`] intentionally omits the path and token so secrets cannot leak
/// into logs or PHP diagnostics. Pass these values only through private
/// startup transport (such as environment variables cleared before running
/// user code).
pub struct FailureCredentials {
    path: PathBuf,
    run_id: NonZeroU64,
    token: [u8; TOKEN_BYTES],
}

impl fmt::Debug for FailureCredentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FailureCredentials")
            .field("run_id", &self.run_id)
            .finish_non_exhaustive()
    }
}

impl FailureCredentials {
    /// Rebuilds [`FailureCredentials`] in the child process from an absolute
    /// socket `path`, nonzero `run_id`, and 64-character lowercase hex
    /// `token` string.
    ///
    /// Does not touch the filesystem; call [`FailureSender::connect`] to open
    /// the socket.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] if `path` is not absolute or
    /// `token` is not 64 lowercase hexadecimal characters.
    pub fn from_transport(path: PathBuf, run_id: NonZeroU64, token: &str) -> io::Result<Self> {
        if !path.is_absolute() || token.len() != TOKEN_BYTES * 2 {
            return Err(invalid_credentials());
        }

        let mut decoded = [0; TOKEN_BYTES];

        for (index, &[high, low]) in token.as_bytes().as_chunks::<2>().0.iter().enumerate() {
            let high = hex_digit(high).ok_or_else(invalid_credentials)?;
            let low = hex_digit(low).ok_or_else(invalid_credentials)?;

            decoded[index] = (high << 4) | low;
        }

        Ok(Self {
            path,
            run_id,
            token: decoded,
        })
    }

    /// Returns the absolute filesystem path of the bound Unix datagram socket.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the nonzero service run ID bound to these credentials.
    pub fn run_id(&self) -> NonZeroU64 {
        self.run_id
    }

    /// Encodes the 32-byte secret token as 64 lowercase hexadecimal characters
    /// for passing into a child process at launch.
    pub fn token_hex(&self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";

        let mut encoded = String::with_capacity(TOKEN_BYTES * 2);

        for byte in self.token {
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 15)]));
        }

        encoded
    }

    fn packet(&self) -> [u8; PACKET_BYTES] {
        let mut packet = [0; PACKET_BYTES];

        packet[..8].copy_from_slice(&MAGIC);
        packet[8..16].copy_from_slice(&self.run_id.get().to_be_bytes());
        packet[16..48].copy_from_slice(&self.token);

        packet
    }
}

fn invalid_credentials() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "invalid private failure credentials",
    )
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

/// Supervisor-side Unix datagram socket and its private `0700` temp directory,
/// bound before spawning the child process.
///
/// Convert this into a Tokio [`FailureReceiver`] with [`Self::into_async`] and
/// keep the receiver alive until the entire child process group has exited
/// (for example, by registering it with
/// [`crate::managed_service::Config::with_failure_guard`]).
pub struct FailureListener {
    socket: UnixDatagram,
    credentials: FailureCredentials,
    directory: TempDir,
}

impl FailureListener {
    /// Creates a private `0700` temporary directory, generates a 32-byte
    /// random token, and binds a nonblocking close-on-exec Unix datagram
    /// socket for `run_id`.
    ///
    /// # Errors
    ///
    /// Returns an [`io::Error`] if creating the directory, setting
    /// permissions, reading OS randomness, or binding the socket fails.
    pub fn bind(run_id: NonZeroU64) -> io::Result<Self> {
        let directory = tempfile::Builder::new().prefix("rf-").tempdir()?;

        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))?;

        let path = directory.path().join("failure");
        let mut token = [0; TOKEN_BYTES];

        getrandom::fill(&mut token).map_err(io::Error::other)?;

        let socket = UnixDatagram::bind(&path)?;

        socket.set_nonblocking(true)?;

        Ok(Self {
            socket,
            credentials: FailureCredentials {
                path,
                run_id,
                token,
            },
            directory,
        })
    }

    /// Returns the [`FailureCredentials`] to pass to the child process being
    /// launched.
    pub fn credentials(&self) -> &FailureCredentials {
        &self.credentials
    }

    /// Registers the bound datagram socket with the current Tokio runtime and
    /// transfers ownership of the socket directory into a [`FailureReceiver`].
    ///
    /// Must be called from inside an active Tokio runtime.
    ///
    /// # Errors
    ///
    /// Returns an [`io::Error`] if Tokio cannot register the socket.
    pub fn into_async(self) -> io::Result<FailureReceiver> {
        Ok(FailureReceiver {
            socket: tokio::net::UnixDatagram::from_std(self.socket)?,
            expected: self.credentials.packet(),
            _directory: self.directory,
        })
    }
}

/// Event returned by [`FailureReceiver::receive`] or
/// [`FailureReceiver::try_receive`].
///
/// Both variants indicate the supervisor should shut down the child tree.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FailureNotice {
    /// Valid authenticated packet carrying a nonzero application failure code.
    ///
    /// Validate the code against your host's known failure codes before
    /// mapping it to a user-facing reason.
    Reported(u8),
    /// Received a datagram with an invalid size, bad header/token, wrong
    /// run ID, or zero failure code.
    IntegrityFailure,
}

/// Async Tokio receiver for child failure datagrams, owning the socket's
/// private temporary directory until dropped.
///
/// Because Unix datagram sockets are connectionless, silence on `receive()`
/// does not tell you when a child exits — pair this with
/// [`crate::managed_service::Service`] and
/// [`crate::managed_service::Config::with_failure_guard`] so
/// the directory stays alive until full process-group cleanup completes.
pub struct FailureReceiver {
    socket: tokio::net::UnixDatagram,
    expected: [u8; PACKET_BYTES],
    _directory: TempDir,
}

impl FailureReceiver {
    /// Awaits the next datagram and authenticates it in constant time.
    ///
    /// Any valid packet returns [`FailureNotice::Reported`]; any malformed or
    /// unauthenticated packet returns [`FailureNotice::IntegrityFailure`].
    ///
    /// # Errors
    ///
    /// Returns an [`io::Error`] if reading from the socket fails.
    pub async fn receive(&self) -> io::Result<FailureNotice> {
        // An extra byte makes every oversized datagram distinguishable, even
        // when the OS truncates a much larger packet to this fixed buffer.
        let mut packet = [0; PACKET_BYTES + 1];
        let count = self.socket.recv(&mut packet).await?;

        Ok(self.notice(&packet, count))
    }

    /// Nonblocking check for a queued datagram (typically called once more
    /// after the child process tree has exited to catch last-moment reports).
    ///
    /// Returns `Ok(None)` when no datagram is queued.
    ///
    /// # Errors
    ///
    /// Returns an [`io::Error`] for non-`WouldBlock` socket errors.
    pub fn try_receive(&self) -> io::Result<Option<FailureNotice>> {
        let mut packet = [0; PACKET_BYTES + 1];
        // SAFETY: the socket owns a nonblocking descriptor and packet is
        // writable for its complete length. Reading directly is necessary:
        // reactor readiness may lag a datagram queued immediately before join.
        let count = unsafe {
            libc::recv(
                self.socket.as_raw_fd(),
                packet.as_mut_ptr().cast(),
                packet.len(),
                0,
            )
        };

        if count == -1 {
            let error = io::Error::last_os_error();

            return if error.kind() == io::ErrorKind::WouldBlock {
                Ok(None)
            } else {
                Err(error)
            };
        }

        let count = count as usize;

        Ok(Some(self.notice(&packet, count)))
    }

    fn notice(&self, packet: &[u8; PACKET_BYTES + 1], count: usize) -> FailureNotice {
        if count != PACKET_BYTES || packet[48] == 0 {
            return FailureNotice::IntegrityFailure;
        }

        let difference = packet[..48]
            .iter()
            .zip(&self.expected[..48])
            .fold(0, |difference, (actual, expected)| {
                difference | (actual ^ expected)
            });

        if difference != 0 {
            return FailureNotice::IntegrityFailure;
        }

        FailureNotice::Reported(packet[48])
    }
}

/// Outcome of [`FailureSender::report`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FailureDelivery {
    /// The kernel accepted the complete authenticated failure datagram.
    Delivered,
    /// The socket buffer was full, meaning another shutdown-triggering
    /// datagram is already queued for the supervisor to read.
    AlreadyPending,
}

/// Child-side datagram sender connected before forking and safe to share across
/// forked descendants.
///
/// Holds a prebuilt packet template so [`FailureSender::report`] can fire a
/// failure code with zero heap allocations and no mutexes.
pub struct FailureSender {
    socket: UnixDatagram,
    packet: [u8; PACKET_BYTES],
}

impl FailureSender {
    /// Opens a nonblocking Unix datagram socket connected to the supervisor's
    /// [`FailureListener`] using `credentials`.
    ///
    /// Connect once during child startup before forking descendants, and do
    /// not expose the socket path or descriptor to PHP code.
    ///
    /// # Errors
    ///
    /// Returns an [`io::Error`] if creating, configuring, or connecting the
    /// socket fails.
    pub fn connect(credentials: &FailureCredentials) -> io::Result<Self> {
        let socket = UnixDatagram::unbound()?;

        socket.set_nonblocking(true)?;
        socket.connect(credentials.path())?;

        Ok(Self {
            socket,
            packet: credentials.packet(),
        })
    }

    /// Sends a fixed-size authenticated failure packet with nonzero `code`,
    /// without allocating, locking, or blocking.
    ///
    /// Returns [`FailureDelivery::AlreadyPending`] when the nonblocking socket
    /// buffer is already full.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] if `code == 0`,
    /// [`io::ErrorKind::WriteZero`] for a partial send, or any underlying
    /// socket error (such as `ECONNREFUSED` or `EINTR`).
    pub fn report(&self, code: u8) -> io::Result<FailureDelivery> {
        if code == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "failure code must be nonzero",
            ));
        }

        let mut packet = self.packet;

        packet[48] = code;

        match self.socket.send(&packet) {
            Ok(PACKET_BYTES) => Ok(FailureDelivery::Delivered),
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "partial private failure datagram",
            )),
            Err(error) if is_queue_full(&error) => Ok(FailureDelivery::AlreadyPending),
            Err(error) => Err(error),
        }
    }
}

/// macOS answers a datagram that finds the receiver's queue full with
/// `ENOBUFS`, and Linux with `EAGAIN`.
fn is_queue_full(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::WouldBlock
        || cfg!(target_os = "macos") && error.raw_os_error() == Some(libc::ENOBUFS)
}

#[cfg(test)]
mod tests;
