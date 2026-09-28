//! #2 — the duplex endpoint registry and the sandbox `echo` TEST endpoint.
//!
//! `ripht_duplex_open(endpoint)` mints a socketpair, registers the PHP end as an
//! opaque reactor handle, and hands the OTHER end to the NAMED endpoint's handler on a
//! detached OS thread. The registry is a GENERIC `name -> handler` map carrying OPAQUE
//! `[u32-BE len][body]` frame bytes: ripht never interprets a frame's schema and never
//! names a real endpoint. The real host registers a render endpoint through its own
//! extension seam; this sandbox registers only the `echo` test endpoint the c18 stage
//! drives. The endpoint handler runs OFF the carrier thread and never enters the PHP
//! engine, so the occupancy model is untouched — exactly like the offload worker.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::sync::OnceLock;

use crate::reactor;

/// A duplex endpoint handler: it takes EXCLUSIVE ownership of its socket end and
/// services OPAQUE framed bytes on its own OS thread. The frame schema and the endpoint
/// name set are CONSUMER POLICY — ripht carries bytes, never meaning.
type Handler = fn(OwnedFd);

/// The generic `name -> handler` endpoint registry. Process-global and built once.
fn registry() -> &'static HashMap<&'static str, Handler> {
    static REGISTRY: OnceLock<HashMap<&'static str, Handler>> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        let mut map: HashMap<&'static str, Handler> = HashMap::new();
        map.insert("echo", echo::run);
        map
    })
}

/// Opens a duplex channel to `endpoint`: registers the PHP end as an opaque reactor
/// handle and spawns the endpoint's handler on a detached thread with the other end.
/// Returns the handle, or a refusal reason — `unknown_endpoint` for an unregistered
/// name, or a socketpair failure reason.
pub fn open(endpoint: &str) -> Result<u64, String> {
    let Some(handler) = registry().get(endpoint).copied() else {
        return Err("unknown_endpoint".to_string());
    };
    reactor::open()?;
    let (handle, endpoint_end) = reactor::duplex_pair()?;
    std::thread::spawn(move || handler(endpoint_end));
    Ok(handle)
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
