//! #2 — the duplex endpoint registry and the sandbox `echo` TEST endpoint.
//!
//! `ripht_duplex_open(endpoint)` mints a socketpair, registers the PHP end as an
//! opaque reactor handle, and hands the OTHER end to the NAMED endpoint's handler on a
//! detached OS thread. Endpoints carry OPAQUE `[u32-BE len][body]` frame bytes: ripht
//! never interprets a frame's schema and never names a real endpoint. The handler runs
//! OFF the carrier thread and never enters the PHP engine, so the occupancy model is
//! untouched — exactly like the offload worker.
//!
//! The registry is extension-shaped and boot-frozen. A host names its [`Contributor`]s
//! on an [`EndpointSet`]; [`EndpointSet::build`] sorts them by name and calls each
//! `register`, whose [`EndpointRegistry::endpoint`] calls claim endpoint names. A name
//! is 1 to 64 bytes of `[a-z0-9_-]` starting with a lowercase letter — the grammar
//! `ripht`'s `ExtensionName` enforces. Collisions are refused as values, never resolved
//! last-wins: a repeated contributor name is [`EndpointError::DuplicateContributor`], and
//! a repeated endpoint name is [`EndpointError::Conflict`] naming the contributor that
//! claimed it first. Sorting first makes that report identical whichever order the
//! contributors were added. [`Endpoints::install`] then freezes the result into the
//! process once; a later install is [`EndpointError::Frozen`] and the first set stays.
//!
//! A host builds and installs before it branches into a fork child, so a re-exec'd
//! sibling (same binary, same contributors) boots with the identical registry.
//!
//! Each opened handler runs inside `catch_unwind`, so a panicking handler ends only its
//! own thread: its socket end drops and the PHP side reads EOF. That containment holds
//! under `panic = "unwind"`; a host built with `panic = "abort"` loses it.
//!
//! At P1 a contributor becomes a `ripht` engine extension whose `register` body keeps
//! the same calls, with one accessor added: `registry.endpoint(name, handler)` becomes
//! `registry.duplex()?.endpoint(name, handler)`.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::os::fd::OwnedFd;
use std::panic::{self, AssertUnwindSafe};
use std::sync::OnceLock;
use std::thread::{self, JoinHandle};

use crate::reactor;

/// A duplex endpoint handler: it takes EXCLUSIVE ownership of its socket end and
/// services OPAQUE framed bytes on its own OS thread. The frame schema and the endpoint
/// name set are CONSUMER POLICY — ripht carries bytes, never meaning.
pub type Handler = fn(OwnedFd);

/// The longest endpoint name, in bytes — `ripht`'s extension-name limit.
const MAX_NAME_LENGTH: usize = 64;

/// The endpoint set the process serves, frozen once by [`Endpoints::install`].
static INSTALLED: OnceLock<Endpoints> = OnceLock::new();

/// One named party that claims endpoints during boot. `register` is a plain `fn`, so a
/// contributor holds no state and its registration is the same on every boot.
#[derive(Clone, Copy, Debug)]
pub struct Contributor {
    pub name: &'static str,
    pub register: fn(&mut EndpointRegistry<'_>) -> Result<(), EndpointError>,
}

/// Why an endpoint set could not be built or installed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EndpointError {
    /// Two contributors share one name.
    DuplicateContributor { contributor: &'static str },
    /// `contributor` claimed a name outside the endpoint-name grammar.
    InvalidName {
        contributor: &'static str,
        name: &'static str,
        reason: &'static str,
    },
    /// `contributor` claimed `key`, which `owner` registered first.
    Conflict {
        contributor: &'static str,
        owner: &'static str,
        key: &'static str,
    },
    /// An endpoint set is already installed in this process.
    Frozen,
}

impl fmt::Display for EndpointError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateContributor { contributor } => {
                write!(
                    formatter,
                    "endpoint contributor {contributor} is added more than once"
                )
            }
            Self::InvalidName {
                contributor,
                name,
                reason,
            } => write!(
                formatter,
                "endpoint contributor {contributor} registered invalid name {name:?}: {reason}"
            ),
            Self::Conflict {
                contributor,
                owner,
                key,
            } => write!(
                formatter,
                "endpoint contributor {contributor} cannot register {key}: {owner} registered it first"
            ),
            Self::Frozen => formatter.write_str("an endpoint set is already installed"),
        }
    }
}

impl std::error::Error for EndpointError {}

/// The contributors a host names at boot, not yet registered.
#[derive(Default)]
pub struct EndpointSet {
    contributors: Vec<Contributor>,
}

impl EndpointSet {
    /// Adds one contributor. Order does not matter: [`EndpointSet::build`] sorts.
    #[must_use]
    pub fn contributor(mut self, contributor: Contributor) -> Self {
        self.contributors.push(contributor);
        self
    }

    /// Registers every contributor in name order and returns the endpoints they claimed.
    ///
    /// # Errors
    ///
    /// Returns [`EndpointError::DuplicateContributor`] for a repeated contributor name,
    /// or the first refusal a contributor's `register` returns.
    pub fn build(mut self) -> Result<Endpoints, EndpointError> {
        self.contributors
            .sort_by_key(|contributor| contributor.name);

        if let Some(pair) = self
            .contributors
            .windows(2)
            .find(|pair| pair[0].name == pair[1].name)
        {
            return Err(EndpointError::DuplicateContributor {
                contributor: pair[0].name,
            });
        }

        let mut endpoints = BTreeMap::new();

        for contributor in &self.contributors {
            let mut registry = EndpointRegistry {
                contributor: contributor.name,
                endpoints: &mut endpoints,
            };

            (contributor.register)(&mut registry)?;
        }

        Ok(Endpoints { endpoints })
    }
}

/// The registration handle one contributor's `register` receives.
pub struct EndpointRegistry<'a> {
    contributor: &'static str,
    endpoints: &'a mut BTreeMap<&'static str, Registration>,
}

impl EndpointRegistry<'_> {
    /// Claims `name` for `handler`.
    ///
    /// # Errors
    ///
    /// Returns [`EndpointError::InvalidName`] when `name` breaks the endpoint-name
    /// grammar, or [`EndpointError::Conflict`] when another contributor claimed it first.
    pub fn endpoint(&mut self, name: &'static str, handler: Handler) -> Result<(), EndpointError> {
        if let Some(reason) = name_problem(name) {
            return Err(EndpointError::InvalidName {
                contributor: self.contributor,
                name,
                reason,
            });
        }

        if let Some(registration) = self.endpoints.get(name) {
            return Err(EndpointError::Conflict {
                contributor: self.contributor,
                owner: registration.owner,
                key: name,
            });
        }

        self.endpoints.insert(
            name,
            Registration {
                owner: self.contributor,
                handler,
            },
        );

        Ok(())
    }
}

/// One claimed endpoint: the contributor that registered it, and its handler.
struct Registration {
    owner: &'static str,
    handler: Handler,
}

/// A built endpoint set, collision-free, waiting to be installed.
pub struct Endpoints {
    endpoints: BTreeMap<&'static str, Registration>,
}

impl Endpoints {
    /// Freezes this set as the process's endpoints. The first install wins.
    ///
    /// # Errors
    ///
    /// Returns [`EndpointError::Frozen`] when a set is already installed; the installed
    /// set is unchanged.
    pub fn install(self) -> Result<(), EndpointError> {
        freeze(&INSTALLED, self)
    }

    fn lookup(&self, name: &str) -> Option<&Registration> {
        self.endpoints.get(name)
    }
}

fn freeze(installed: &OnceLock<Endpoints>, endpoints: Endpoints) -> Result<(), EndpointError> {
    installed.set(endpoints).map_err(|_| EndpointError::Frozen)
}

/// The rule `name` breaks, in `ripht`'s `ExtensionName` check order, or `None`.
fn name_problem(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        return Some("must not be empty");
    }

    if name.len() > MAX_NAME_LENGTH {
        return Some("must be at most 64 bytes");
    }

    if !name.starts_with(|first: char| first.is_ascii_lowercase()) {
        return Some("must start with a lowercase ASCII letter");
    }

    let allowed = |character: char| {
        character.is_ascii_lowercase()
            || character.is_ascii_digit()
            || matches!(character, '-' | '_')
    };

    if !name.chars().all(allowed) {
        return Some("may contain only lowercase ASCII letters, digits, '-', and '_'");
    }

    None
}

/// Opens a duplex channel to `endpoint`: registers the PHP end as an opaque reactor
/// handle and spawns the endpoint's handler on a detached thread with the other end.
/// Returns the handle, or a refusal reason — `unknown_endpoint` when no set is
/// installed or the name is not in it, a socketpair failure reason, or a thread-spawn
/// failure reason.
pub fn open(endpoint: &str) -> Result<u64, String> {
    let Some(registration) = INSTALLED
        .get()
        .and_then(|endpoints| endpoints.lookup(endpoint))
    else {
        return Err("unknown_endpoint".to_string());
    };

    reactor::open()?;
    let (handle, endpoint_end) = reactor::duplex_pair()?;

    // A failed spawn has already dropped `endpoint_end`; closing the PHP end too keeps
    // the refused open from leaving a registered handle behind.
    if let Err(error) = spawn_handler(registration.handler, endpoint_end) {
        let _ = reactor::close(handle);

        return Err(format!("duplex_spawn: {error}"));
    }

    Ok(handle)
}

/// Runs `handler` on its own detached thread. A panic stops at `catch_unwind` inside
/// the thread body: the handler's socket end drops during the unwind, so the peer reads
/// EOF, and the panic never reaches the thread boundary or the process.
fn spawn_handler(handler: Handler, fd: OwnedFd) -> io::Result<JoinHandle<()>> {
    thread::Builder::new().spawn(move || {
        // `AssertUnwindSafe` is sound here: the closure owns `fd` outright and shares
        // no state with any other thread, so nothing observes a half-updated value.
        let _ = panic::catch_unwind(AssertUnwindSafe(move || handler(fd)));
    })
}

/// The sandbox `echo` test endpoint's contributor: it claims the `echo` name the c18
/// stage opens.
pub const ECHO: Contributor = Contributor {
    name: "sandbox-echo",
    register: register_echo,
};

fn register_echo(registry: &mut EndpointRegistry<'_>) -> Result<(), EndpointError> {
    registry.endpoint("echo", echo::run)
}

/// The sandbox `echo` test endpoint: a controllable far side that exercises every c18
/// assertion. It acks each command frame it reads (emit->endpoint), steadily emits
/// standalone event frames (endpoint->PHP, and inbound flow during outbound
/// backpressure), can be told to drain SLOWLY (backing PHP's outbound up for the
/// no-HOL proof), and touches an observable cleanup marker on EOF (observable close).
/// The whole per-frame schema below is TEST POLICY, opaque to ripht.
mod echo {
    use std::fs;
    use std::io;
    use std::os::fd::{AsRawFd, OwnedFd, RawFd};
    use std::thread;
    use std::time::Duration;

    /// The idle floor between read cycles, so a fast endpoint neither busy-spins nor
    /// starves — the slow-drain knob raises it well above this.
    const IDLE: Duration = Duration::from_micros(200);

    /// Control config parsed from the FIRST frame the PHP side sends (test-endpoint
    /// POLICY — ripht never interprets it): how many standalone event frames to emit,
    /// how long to sleep between read cycles (the slow-drain knob that backs PHP's
    /// outbound up), and the path to write on EOF (the observable cleanup marker).
    struct Config {
        events: u32,
        drain: Duration,
        marker: Option<String>,
        /// When set, emit ALL events up front BEFORE reading a single command — so PHP's
        /// outbound provably backs up (nothing drains the socket) while inbound events keep
        /// arriving. The deterministic no-HOL pressure source, free of OS-buffer-size luck.
        emit_first: bool,
    }

    pub fn run(fd: OwnedFd) {
        // Best-effort: a test endpoint. Any I/O error simply ends the thread, and PHP
        // observes EOF on its end.
        let _ = serve(&fd);
    }

    fn serve(fd: &OwnedFd) -> io::Result<()> {
        let raw = fd.as_raw_fd();
        set_nonblocking(raw)?;
        let mut buffer: Vec<u8> = Vec::new();

        // Block for the first (config) frame — the endpoint needs its knobs before it
        // starts emitting or draining.
        let config = loop {
            match read_into(raw, &mut buffer)? {
                Reads::Eof => return Ok(()),
                Reads::Data => {
                    if let Some(body) = take_frame(&mut buffer) {
                        break parse_config(&body);
                    }
                }
                Reads::Idle => thread::sleep(IDLE),
            }
        };

        // Handshake: emit RDY once configured, so PHP knows the config frame landed before
        // it emits commands (in coalesce mode a command emitted too early would replace an
        // unsent config frame in the single slot).
        write_frame(raw, b"RDY")?;

        // Whatever ends the pump — a clean EOF, or an EPIPE from PHP closing mid-write —
        // touch the observable cleanup marker (the far-side proof of an observable close).
        let outcome = pump(raw, &mut buffer, &config);
        if let Some(marker) = &config.marker {
            let _ = fs::write(marker, b"echo-endpoint-cleanup");
        }

        outcome
    }

    /// The post-handshake service loop: paced event emission, slow-drain reads, and an ack
    /// per complete command. Returns on EOF (`Ok`) or on any read/write error (`Err`); the
    /// caller writes the cleanup marker either way.
    fn pump(raw: RawFd, buffer: &mut Vec<u8>, config: &Config) -> io::Result<()> {
        let mut emitted = 0_u32;

        // Optional up-front phase: emit ALL events without reading, so PHP's outbound backs
        // up deterministically (the socket fills, nothing drains it) while these inbound
        // events keep arriving — the no-HOL proof, independent of OS buffer sizing.
        if config.emit_first {
            while emitted < config.events {
                write_frame(raw, format!("EV:{emitted}").as_bytes())?;
                emitted += 1;
                thread::sleep(if config.drain.is_zero() {
                    IDLE
                } else {
                    config.drain
                });
            }
        }

        loop {
            // Paced inbound: emit one standalone EVENT frame per cycle until `events`
            // is exhausted, so PHP's inbound keeps flowing even while its outbound is
            // backed up (the no-HOL proof).
            if emitted < config.events {
                write_frame(raw, format!("EV:{emitted}").as_bytes())?;
                emitted += 1;
            }

            // The slow-drain knob: sleeping before each read backs PHP's outbound up —
            // the socket buffer fills — without ever dropping a byte.
            thread::sleep(if config.drain.is_zero() {
                IDLE
            } else {
                config.drain
            });

            if let Reads::Eof = read_into(raw, buffer)? {
                return Ok(());
            }

            // Ack every complete command frame received: proves emit->endpoint, and
            // gives PHP a lossless/coalesce count plus the latest command echoed back.
            while let Some(command) = take_frame(buffer) {
                let mut ack = b"ACK:".to_vec();
                ack.extend_from_slice(&command);
                write_frame(raw, &ack)?;
            }
        }
    }

    fn parse_config(body: &[u8]) -> Config {
        let text = String::from_utf8_lossy(body);
        let mut config = Config {
            events: 0,
            drain: Duration::ZERO,
            marker: None,
            emit_first: false,
        };
        for token in text.split_whitespace() {
            let Some((key, value)) = token.split_once('=') else {
                continue;
            };
            match key {
                "events" => config.events = value.parse().unwrap_or(0),
                "drain_us" => config.drain = Duration::from_micros(value.parse().unwrap_or(0)),
                "marker" => config.marker = Some(value.to_string()),
                "emit_first" => config.emit_first = value != "0",
                _ => {}
            }
        }
        config
    }

    /// Puts the endpoint end into non-blocking mode, preserving its other open-file
    /// flags, so paced emitting is never stalled by a blocking read.
    fn set_nonblocking(fd: RawFd) -> io::Result<()> {
        // SAFETY: `fd` is the owned endpoint end; F_GETFL/F_SETFL only read or modify
        // the descriptor's open-file flags, never memory.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// One non-blocking read attempt, distinguishing data, would-block, and EOF.
    enum Reads {
        Data,
        Idle,
        Eof,
    }

    fn read_into(fd: RawFd, buffer: &mut Vec<u8>) -> io::Result<Reads> {
        let mut chunk = [0_u8; 4096];
        // SAFETY: `fd` is the owned endpoint end; `chunk` is a valid local buffer.
        let read = unsafe { libc::read(fd, chunk.as_mut_ptr().cast(), chunk.len()) };
        if read > 0 {
            buffer.extend_from_slice(&chunk[..read as usize]);
            Ok(Reads::Data)
        } else if read == 0 {
            Ok(Reads::Eof)
        } else {
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(code) if code == libc::EAGAIN || code == libc::EWOULDBLOCK => Ok(Reads::Idle),
                _ => Err(error),
            }
        }
    }

    /// Takes one length-delimited frame off the front of `buffer`, or `None` when a
    /// whole frame has not arrived yet.
    fn take_frame(buffer: &mut Vec<u8>) -> Option<Vec<u8>> {
        if buffer.len() < 4 {
            return None;
        }
        let len = u32::from_be_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]) as usize;
        if buffer.len() < 4 + len {
            return None;
        }
        let body = buffer[4..4 + len].to_vec();
        buffer.drain(..4 + len);
        Some(body)
    }

    /// Writes one full length-delimited frame, retrying on a full socket buffer (a
    /// would-block after a short `send`). A closed peer (EPIPE) returns the error so the
    /// endpoint thread ends.
    fn write_frame(fd: RawFd, body: &[u8]) -> io::Result<()> {
        let mut data = Vec::with_capacity(4 + body.len());
        data.extend_from_slice(&(body.len() as u32).to_be_bytes());
        data.extend_from_slice(body);

        #[cfg(target_os = "linux")]
        let flags = libc::MSG_NOSIGNAL;
        #[cfg(not(target_os = "linux"))]
        let flags = 0;

        let mut offset = 0;
        while offset < data.len() {
            // SAFETY: `fd` is the owned endpoint end; `data[offset..]` is a valid slice.
            let sent = unsafe {
                libc::send(
                    fd,
                    data[offset..].as_ptr().cast(),
                    data.len() - offset,
                    flags,
                )
            };
            if sent > 0 {
                offset += sent as usize;
            } else {
                let error = io::Error::last_os_error();
                match error.raw_os_error() {
                    Some(code) if code == libc::EAGAIN || code == libc::EWOULDBLOCK => {
                        thread::sleep(IDLE);
                    }
                    _ => return Err(error),
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::Read;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::sync::OnceLock;

    use super::{Contributor, EndpointError, EndpointRegistry, EndpointSet, freeze, spawn_handler};

    const ALPHA: Contributor = Contributor {
        name: "alpha",
        register: register_probe,
    };

    const BETA: Contributor = Contributor {
        name: "beta",
        register: register_probe,
    };

    fn register_probe(registry: &mut EndpointRegistry<'_>) -> Result<(), EndpointError> {
        registry.endpoint("probe", idle)
    }

    fn idle(_: OwnedFd) {}

    fn panics(_: OwnedFd) {
        panic!("contributed handler panicked");
    }

    #[test]
    fn repeat_endpoint_name_is_a_conflict_in_either_order() {
        let forward = EndpointSet::default()
            .contributor(ALPHA)
            .contributor(BETA)
            .build()
            .err();
        let reverse = EndpointSet::default()
            .contributor(BETA)
            .contributor(ALPHA)
            .build()
            .err();

        let conflict = EndpointError::Conflict {
            contributor: "beta",
            owner: "alpha",
            key: "probe",
        };

        assert_eq!(forward, Some(conflict.clone()));
        assert_eq!(reverse, Some(conflict));
    }

    #[test]
    fn repeat_contributor_name_is_refused() {
        let repeated = EndpointSet::default()
            .contributor(ALPHA)
            .contributor(ALPHA)
            .build()
            .err();

        assert_eq!(
            repeated,
            Some(EndpointError::DuplicateContributor {
                contributor: "alpha"
            })
        );
    }

    #[test]
    fn second_install_is_refused_as_frozen() {
        let installed = OnceLock::new();
        let first = EndpointSet::default()
            .contributor(ALPHA)
            .build()
            .expect("alpha builds");
        let second = EndpointSet::default()
            .contributor(BETA)
            .build()
            .expect("beta builds");

        assert_eq!(freeze(&installed, first), Ok(()));
        assert_eq!(freeze(&installed, second), Err(EndpointError::Frozen));

        let owner = installed
            .get()
            .and_then(|endpoints| endpoints.lookup("probe"))
            .map(|registration| registration.owner);

        assert_eq!(owner, Some("alpha"), "the first install must still win");
    }

    #[test]
    fn invalid_endpoint_name_is_refused() {
        let mut endpoints = BTreeMap::new();
        let mut registry = EndpointRegistry {
            contributor: "alpha",
            endpoints: &mut endpoints,
        };
        let longest: &'static str = "a".repeat(64).leak();
        let too_long: &'static str = "a".repeat(65).leak();

        for name in ["", "1x", "Probe", "a b", too_long] {
            let refused = registry.endpoint(name, idle);

            assert!(
                matches!(
                    refused,
                    Err(EndpointError::InvalidName { contributor: "alpha", name: refused_name, .. })
                        if refused_name == name
                ),
                "{name:?} must be refused as an invalid name, got {refused:?}"
            );
        }

        assert_eq!(registry.endpoint(longest, idle), Ok(()));
    }

    #[test]
    fn panicking_handler_ends_its_thread_and_the_peer_sees_eof() {
        let (endpoint_end, mut peer) = UnixStream::pair().expect("socketpair");

        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let joined = spawn_handler(panics, OwnedFd::from(endpoint_end))
            .expect("spawn the handler thread")
            .join();
        std::panic::set_hook(hook);

        assert!(
            joined.is_ok(),
            "the handler's panic escaped its thread body"
        );

        let mut byte = [0_u8; 1];

        assert_eq!(
            peer.read(&mut byte).expect("peer read"),
            0,
            "peer must see EOF"
        );
    }
}
