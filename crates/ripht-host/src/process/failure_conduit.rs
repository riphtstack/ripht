//! A private, generation-scoped failure channel for a supervised process tree.
//!
//! The parent binds before launch; the child connects before forking and shares
//! one immutable sender with descendants. Every received datagram enables host
//! shutdown: an authenticated code reports a failure, and malformed traffic
//! reports channel corruption. This fail-closed rule makes a full send queue a
//! coalesced failure, including when the queued packet is unauthenticated.
//! Receiving never interprets datagram silence as peer closure.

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

/// Startup-only credentials. Never include these in PHP facts or diagnostics.
pub struct FailureCredentials {
    path: PathBuf,
    generation: NonZeroU64,
    token: [u8; TOKEN_BYTES],
}

impl fmt::Debug for FailureCredentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FailureCredentials")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl FailureCredentials {
    /// Restores private startup transport without opening any filesystem path.
    ///
    /// # Errors
    /// Refuses malformed tokens and relative or empty socket paths.
    pub fn from_transport(path: PathBuf, generation: NonZeroU64, token: &str) -> io::Result<Self> {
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
            generation,
            token: decoded,
        })
    }

    /// Returns the Rust-only launch path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the exact supervised generation.
    pub fn generation(&self) -> NonZeroU64 {
        self.generation
    }

    /// Encodes the secret for Rust-only startup transport.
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
        packet[8..16].copy_from_slice(&self.generation.get().to_be_bytes());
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

/// A parent-owned listener and its private directory.
///
/// Keep this value alive until the entire exact child tree has been cleaned up.
/// The containing host must supervise its receive future, including panic and
/// cancellation; dropping a listener is not a child-visible EOF notification.
pub struct FailureListener {
    socket: UnixDatagram,
    credentials: FailureCredentials,
    directory: TempDir,
}

impl FailureListener {
    /// Binds a nonblocking, close-on-exec socket before the child is launched.
    ///
    /// # Errors
    /// Reports random generation, private directory, or socket setup failures.
    pub fn bind(generation: NonZeroU64) -> io::Result<Self> {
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
                generation,
                token,
            },
            directory,
        })
    }

    /// Returns credentials for the exact pending launch.
    pub fn credentials(&self) -> &FailureCredentials {
        &self.credentials
    }

    /// Attaches the socket to the owning host's existing Tokio runtime.
    ///
    /// # Errors
    /// Reports registration failures. Call within an entered Tokio runtime.
    pub fn into_async(self) -> io::Result<FailureReceiver> {
        Ok(FailureReceiver {
            socket: tokio::net::UnixDatagram::from_std(self.socket)?,
            expected: self.credentials.packet(),
            _directory: self.directory,
        })
    }
}

/// One shutdown-enabling observation, without product-level reason policy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FailureNotice {
    /// Authenticated nonzero code; the host must validate its reason allowlist.
    Reported(u8),
    /// Invalid framing, credentials, generation, or zero code.
    IntegrityFailure,
}

/// Runtime-attached receiver whose directory remains owned through cleanup.
pub struct FailureReceiver {
    socket: tokio::net::UnixDatagram,
    expected: [u8; PACKET_BYTES],
    _directory: TempDir,
}

impl FailureReceiver {
    /// Waits for one datagram; malformed traffic is an explicit failure fact.
    ///
    /// # Errors
    /// Reports receive errors that the host must turn into monitor failure.
    pub async fn receive(&self) -> io::Result<FailureNotice> {
        // An extra byte makes every oversized datagram distinguishable, even
        // when the OS truncates a much larger packet to this fixed buffer.
        let mut packet = [0; PACKET_BYTES + 1];
        let count = self.socket.recv(&mut packet).await?;

        Ok(self.notice(&packet, count))
    }

    /// Checks one queued report after exact producer-tree cleanup.
    ///
    /// # Errors
    /// Reports receive errors; only an empty queue returns `None`.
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

/// Successful publication or coalescing with a queued shutdown-enabling packet.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FailureDelivery {
    /// The kernel accepted this complete datagram.
    Delivered,
    /// The full queue already contains a report or channel-integrity failure.
    AlreadyPending,
}

/// An immutable sender shared by synchronous callbacks and fork descendants.
pub struct FailureSender {
    socket: UnixDatagram,
    packet: [u8; PACKET_BYTES],
}

impl FailureSender {
    /// Connects before the process forks; no descriptor or path crosses PHP.
    ///
    /// # Errors
    /// Reports missing peers and socket configuration failures.
    pub fn connect(credentials: &FailureCredentials) -> io::Result<Self> {
        let socket = UnixDatagram::unbound()?;

        socket.set_nonblocking(true)?;
        socket.connect(credentials.path())?;

        Ok(Self {
            socket,
            packet: credentials.packet(),
        })
    }

    /// Sends one fixed-size failure code without allocation, mutex, or retry.
    ///
    /// # Errors
    /// Refuses zero, interrupted or disconnected sends, and partial datagrams.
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
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                Ok(FailureDelivery::AlreadyPending)
            }
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests;
