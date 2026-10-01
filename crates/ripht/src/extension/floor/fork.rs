//! Rust-owned forking: what `ripht_process_run` spawns and how the spawned child
//! boots.
//!
//! ```text
//! parent  ripht_process_run
//!         -> socketpair; preamble written to the parent end
//!         -> spawn current_exe   stdin /dev/null, RIPHT_FORK_CHILD=1, _FD=<n>
//!         -> (handle, pid)       PHP writes its init frame after the preamble
//! child   EngineProcess::enter sees RIPHT_FORK_CHILD=1
//!         -> strip both markers from environ
//!         -> read exactly the preamble (bounded wait)
//!         -> install endpoints + secret, start the engine, adopt the fd
//!         -> require_once <autoload>; exit(\Ripht\Runtime\ForkChild::main())
//! ```
//!
//! The preamble carries what the child's Rust needs before any PHP runs: the
//! autoload file the host chose and the fingerprint key. Neither ever enters the
//! environment or argv, so neither shows in `ps`, `/proc/<pid>/environ`, or
//! `getenv()`. It is one frame, `[u32-BE body_len]` then a body of `b"RPF"`, a
//! version byte, `[u32-BE len][autoload]`, and `[u32-BE len][secret]` (an empty
//! secret when none is installed). The child reads exactly that frame and not a
//! byte more, so the PHP init frame that follows it on the same stream is left for
//! PHP. A missing, truncated, over-long, or unrecognized preamble ends the child
//! with [`BOOT_REFUSED`] before the engine starts and without writing to stdout.

use std::env;
use std::fmt;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ripht_php_sapi::{CliRequest, RiphtSapi, SapiConfig};

use super::children;
use super::mac::{self, FingerprintSecret};
use super::process;
use super::reactor;
use crate::extension::RegisteredExtensions;

/// Set to `1` on a spawned fork child, so its `EngineProcess::enter` boots the
/// child instead of returning. Stripped from the child's environment at once.
pub(crate) const FORK_CHILD_MARKER: &str = "RIPHT_FORK_CHILD";

/// The inherited socketpair end's descriptor number, for the child's Rust only.
/// Stripped from the child's environment at once.
pub(crate) const FORK_CHILD_FD: &str = "RIPHT_FORK_CHILD_FD";

/// The child's opaque reactor handle, passed to its PHP as request environment.
pub(crate) const FORK_CHILD_HANDLE: &str = "RIPHT_FORK_CHILD_HANDLE";

/// The preamble's leading bytes.
const MAGIC: &[u8; 3] = b"RPF";

/// The preamble layout this build writes and accepts.
const VERSION: u8 = 1;

/// The longest autoload path a preamble carries, in bytes.
pub(crate) const MAX_AUTOLOAD_LENGTH: usize = 4096;

/// The longest key a preamble carries, in bytes.
const MAX_SECRET_LENGTH: usize = mac::MAX_TRANSFER_LENGTH;

/// Magic, version, and the two length prefixes.
const FIXED_BODY_LENGTH: usize = MAGIC.len() + 1 + 4 + 4;

/// The longest preamble body a child accepts.
const MAX_BODY_LENGTH: usize = FIXED_BODY_LENGTH + MAX_AUTOLOAD_LENGTH + MAX_SECRET_LENGTH;

/// How long a child waits for its whole preamble.
const PREAMBLE_TIMEOUT: Duration = Duration::from_secs(5);

/// The child's exit status when it refuses to boot: a bad descriptor, a bad
/// preamble, or an engine that would not start.
pub(crate) const BOOT_REFUSED: i32 = 98;

/// The child's exit status when its PHP could not be executed at all.
const EXECUTION_FAILED: i32 = 97;

/// Set once `EngineProcess::enter` has installed the endpoint table in this
/// process. Until then `ripht_process_run` refuses `fork_entry_unwired`.
static ENTRY_WIRED: AtomicBool = AtomicBool::new(false);

/// The autoload file every child of this process requires, set once.
static FORK_BOOT: OnceLock<Vec<u8>> = OnceLock::new();

/// Marks this process's engine entry as wired.
pub(crate) fn wire_entry() {
    ENTRY_WIRED.store(true, Ordering::Release);
}

/// Records the autoload file children require. The first call wins; a later call
/// returns `false` and changes nothing. The path is validated by the caller.
pub(crate) fn set_boot(autoload: &Path) -> bool {
    FORK_BOOT
        .set(autoload.as_os_str().as_bytes().to_vec())
        .is_ok()
}

/// Whether this process was spawned by [`spawn_child`].
pub(crate) fn is_fork_child() -> bool {
    env::var_os(FORK_CHILD_MARKER).is_some_and(|marker| marker == "1")
}

/// Spawns the child behind `ripht_process_run` and returns its parent-end handle
/// and pid, or a refusal reason.
///
/// Refuses `fork_entry_unwired` until `EngineProcess::enter` ran and
/// `fork_boot_unavailable` until a fork boot is set: an unwired process never
/// forks. The child is this same executable, so it links the same static PHP and
/// extensions; its stdin is `/dev/null` and its stdout and stderr are inherited.
/// The pid is recorded in the children table before it is returned, so
/// `ripht_process_kill` and `ripht_process_reap` accept it. Dropping the `Child`
/// neither waits nor kills (std contract); PHP reaps the pid through that table.
pub(crate) fn spawn_child() -> Result<(u64, i64), String> {
    if !ENTRY_WIRED.load(Ordering::Acquire) {
        return Err("fork_entry_unwired".to_string());
    }

    let Some(autoload) = FORK_BOOT.get() else {
        return Err("fork_boot_unavailable".to_string());
    };

    let exe = env::current_exe().map_err(|error| format!("current_exe: {error}"))?;
    let preamble = encode_preamble(autoload, mac::transfer_key().as_deref())?;

    reactor::open()?;
    let (handle, child_end) = reactor::spawn_socketpair(&preamble)?;

    let spawned = Command::new(exe)
        .stdin(Stdio::null())
        .env(FORK_CHILD_MARKER, "1")
        .env(FORK_CHILD_FD, child_end.as_raw_fd().to_string())
        .spawn();

    // The parent's copy of the child end closes here on both paths, leaving the
    // child as the only holder: a child that dies before replying reaches the
    // parent's read as EOF, never a hang.
    drop(child_end);

    match spawned {
        Ok(child) => {
            children::record(child.id());

            Ok((handle, i64::from(child.id())))
        }
        Err(error) => {
            let _ = reactor::close(handle);

            Err(format!("spawn: {error}"))
        }
    }
}

/// Builds the preamble frame.
///
/// # Errors
///
/// Returns `fork_preamble_bound` when either field exceeds its bound, which the
/// setters already prevent.
fn encode_preamble(autoload: &[u8], secret: Option<&[u8]>) -> Result<Vec<u8>, String> {
    let secret = secret.unwrap_or_default();

    if autoload.len() > MAX_AUTOLOAD_LENGTH || secret.len() > MAX_SECRET_LENGTH {
        return Err("fork_preamble_bound".to_string());
    }

    let body_length = FIXED_BODY_LENGTH + autoload.len() + secret.len();
    let mut frame = Vec::with_capacity(4 + body_length);

    frame.extend_from_slice(&length_prefix(body_length));
    frame.extend_from_slice(MAGIC);
    frame.push(VERSION);
    frame.extend_from_slice(&length_prefix(autoload.len()));
    frame.extend_from_slice(autoload);
    frame.extend_from_slice(&length_prefix(secret.len()));
    frame.extend_from_slice(secret);

    Ok(frame)
}

/// A length already bounded far below `u32::MAX`, as big-endian bytes.
fn length_prefix(length: usize) -> [u8; 4] {
    u32::try_from(length).unwrap_or(u32::MAX).to_be_bytes()
}

/// What a child's preamble carries.
#[derive(Debug, PartialEq, Eq)]
struct Preamble {
    autoload: Vec<u8>,
    secret: Option<Vec<u8>>,
}

/// Why a child refused its preamble.
#[derive(Debug)]
enum PreambleError {
    /// The stream ended, timed out, or failed before the frame was complete.
    Read(io::Error),
    /// The body length is outside the accepted range.
    Length(usize),
    /// The body does not start with the magic bytes.
    Magic,
    /// The body names a layout this build does not know.
    Version(u8),
    /// A field length overruns the body or its bound, or bytes are left over.
    Layout,
}

impl fmt::Display for PreambleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(error) => write!(formatter, "preamble unreadable: {error}"),
            Self::Length(length) => write!(formatter, "preamble body length {length} refused"),
            Self::Magic => formatter.write_str("preamble magic mismatch"),
            Self::Version(version) => write!(formatter, "preamble version {version} unsupported"),
            Self::Layout => formatter.write_str("preamble fields malformed"),
        }
    }
}

/// Reads exactly one preamble frame from `stream` and never a byte past it.
fn read_preamble(stream: &mut impl Read) -> Result<Preamble, PreambleError> {
    let mut prefix = [0_u8; 4];

    stream
        .read_exact(&mut prefix)
        .map_err(PreambleError::Read)?;

    let length = u32::from_be_bytes(prefix) as usize;

    if !(FIXED_BODY_LENGTH..=MAX_BODY_LENGTH).contains(&length) {
        return Err(PreambleError::Length(length));
    }

    let mut body = vec![0_u8; length];

    stream.read_exact(&mut body).map_err(PreambleError::Read)?;

    parse_body(&body)
}

fn parse_body(body: &[u8]) -> Result<Preamble, PreambleError> {
    let (magic, rest) = body.split_first_chunk::<3>().ok_or(PreambleError::Layout)?;

    if magic != MAGIC {
        return Err(PreambleError::Magic);
    }

    let (&version, rest) = rest.split_first().ok_or(PreambleError::Layout)?;

    if version != VERSION {
        return Err(PreambleError::Version(version));
    }

    let (autoload, rest) = take_field(rest, MAX_AUTOLOAD_LENGTH)?;
    let (secret, rest) = take_field(rest, MAX_SECRET_LENGTH)?;

    if autoload.is_empty() || !rest.is_empty() {
        return Err(PreambleError::Layout);
    }

    Ok(Preamble {
        autoload: autoload.to_vec(),
        secret: (!secret.is_empty()).then(|| secret.to_vec()),
    })
}

/// Splits one `[u32-BE len][bytes]` field of at most `bound` bytes off `input`.
fn take_field(input: &[u8], bound: usize) -> Result<(&[u8], &[u8]), PreambleError> {
    let (prefix, rest) = input
        .split_first_chunk::<4>()
        .ok_or(PreambleError::Layout)?;
    let length = u32::from_be_bytes(*prefix) as usize;

    if length > bound || length > rest.len() {
        return Err(PreambleError::Layout);
    }

    Ok(rest.split_at(length))
}

/// Why a child did not reach its PHP.
#[derive(Debug)]
enum ChildBootError {
    Descriptor(String),
    Preamble(PreambleError),
    Engine(String),
    Reactor(String),
}

impl fmt::Display for ChildBootError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Descriptor(reason) => write!(formatter, "inherited descriptor: {reason}"),
            Self::Preamble(error) => error.fmt(formatter),
            Self::Engine(reason) => write!(formatter, "engine: {reason}"),
            Self::Reactor(reason) => write!(formatter, "reactor: {reason}"),
        }
    }
}

/// Boots this fork child and exits with its PHP's status. Never returns.
///
/// Only `EngineProcess::enter` calls this, as the first call in `main`, so this
/// process is still single-threaded. The floor state is reset before every exit,
/// which restores any standard descriptor flags the child's PHP changed.
pub(crate) fn run_child(registered: &'static RegisteredExtensions) -> ! {
    let named = env::var_os(FORK_CHILD_FD);

    // SAFETY: `remove_var` is unsound only while another thread reads or writes the
    // environment. This runs at the top of the child's `main`, inside
    // `EngineProcess::enter`, whose contract is to be the first call there: the
    // process was exec'd moments ago and has spawned no thread yet.
    unsafe {
        env::remove_var(FORK_CHILD_MARKER);
        env::remove_var(FORK_CHILD_FD);
    }

    let status = match boot_child(named.as_deref(), registered) {
        Ok(status) => status,
        Err(error) => {
            let _ = writeln!(io::stderr(), "ripht fork child refused to boot: {error}");

            BOOT_REFUSED
        }
    };

    super::reset();

    std::process::exit(status);
}

fn boot_child(
    named: Option<&std::ffi::OsStr>,
    registered: &'static RegisteredExtensions,
) -> Result<i32, ChildBootError> {
    let fd = inherited_descriptor(named)?;
    let (fd, preamble) = consume_preamble(fd)?;

    // A child is an engine process of its own: it serves the same endpoints and
    // offload jobs, and may fork again with the same autoload file and key.
    let _ = super::install(registered);
    wire_entry();
    let _ = FORK_BOOT.set(preamble.autoload.clone());

    if let Some(secret) = preamble.secret {
        let _ = mac::install(FingerprintSecret::from_transferred(secret));
    }

    let config = SapiConfig::new()
        .sapi_name("cli")
        .ini_entry("max_execution_time", "0");

    process::configure_engine(config, registered)
        .map_err(|error| ChildBootError::Engine(error.to_string()))?;
    RiphtSapi::start().map_err(|error| ChildBootError::Engine(error.to_string()))?;
    process::ignore_sigpipe();

    reactor::open().map_err(ChildBootError::Reactor)?;
    let handle = reactor::adopt(fd).map_err(ChildBootError::Reactor)?;

    Ok(run_boot_php(&preamble.autoload, handle))
}

/// Takes ownership of the descriptor the parent named, after checking it is an open
/// socket.
fn inherited_descriptor(named: Option<&std::ffi::OsStr>) -> Result<OwnedFd, ChildBootError> {
    let raw = named
        .and_then(|value| value.to_str())
        .and_then(|value| value.parse::<RawFd>().ok())
        .filter(|fd| *fd > 2)
        .ok_or_else(|| {
            ChildBootError::Descriptor(format!("{FORK_CHILD_FD} is not a descriptor"))
        })?;

    // SAFETY: an all-zero `stat` is a valid value for `fstat` to fill.
    let mut status: libc::stat = unsafe { std::mem::zeroed() };

    // SAFETY: `fstat` only reads `raw`'s metadata into `status`, a valid out pointer.
    if unsafe { libc::fstat(raw, &raw mut status) } < 0 {
        return Err(ChildBootError::Descriptor(
            io::Error::last_os_error().to_string(),
        ));
    }

    if status.st_mode & libc::S_IFMT != libc::S_IFSOCK {
        return Err(ChildBootError::Descriptor("not a socket".to_string()));
    }

    // SAFETY: `raw` is an open socket (checked above) and is the end the parent
    // left inheritable for this process alone; nothing else in this freshly exec'd
    // process has claimed it, so this is its only owner.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

/// Reads the preamble off `fd` within [`PREAMBLE_TIMEOUT`].
///
/// The wait is a `poll` before each read rather than a socket receive timeout,
/// because setting a socket option fails once the parent closed its end, and a
/// child must still read what the parent wrote before closing.
fn consume_preamble(fd: OwnedFd) -> Result<(OwnedFd, Preamble), ChildBootError> {
    let mut reader = DeadlineReader {
        fd: &fd,
        deadline: Instant::now() + PREAMBLE_TIMEOUT,
    };
    let preamble = read_preamble(&mut reader).map_err(ChildBootError::Preamble)?;

    Ok((fd, preamble))
}

/// Reads from a descriptor, failing with `TimedOut` once `deadline` passes.
struct DeadlineReader<'fd> {
    fd: &'fd OwnedFd,
    deadline: Instant,
}

impl Read for DeadlineReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            let remaining = self.deadline.saturating_duration_since(Instant::now());

            if remaining.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }

            let mut ready = libc::pollfd {
                fd: self.fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let millis =
                libc::c_int::try_from(remaining.as_millis().max(1)).unwrap_or(libc::c_int::MAX);

            // SAFETY: `ready` is one valid pollfd for the call's duration.
            let polled = unsafe { libc::poll(&raw mut ready, 1, millis) };

            if polled < 0 {
                let error = io::Error::last_os_error();

                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }

                return Err(error);
            }

            if polled == 0 {
                continue;
            }

            // SAFETY: the descriptor is owned by the caller for this call, and
            // `buffer` is valid for `buffer.len()` bytes.
            let read = unsafe {
                libc::read(
                    self.fd.as_raw_fd(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                )
            };

            if read < 0 {
                let error = io::Error::last_os_error();

                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }

                return Err(error);
            }

            return Ok(read as usize);
        }
    }
}

/// Runs the boot PHP and returns the process exit status. PHP output goes straight
/// to the inherited stdout, flushed per chunk, because `ForkChild` may end the
/// process without returning.
fn run_boot_php(autoload: &[u8], handle: u64) -> i32 {
    let command = CliRequest::new()
        .with_env(FORK_CHILD_HANDLE, handle.to_string())
        .build_inline(boot_code(autoload));

    let executed = RiphtSapi::execute_cli_streaming(command, |chunk| {
        let mut stdout = io::stdout().lock();

        let _ = stdout.write_all(chunk);
        let _ = stdout.flush();
    });

    match executed {
        Ok(result) => i32::from(crate::command::exit_code(&result)),
        Err(error) => {
            let _ = writeln!(io::stderr(), "ripht fork child could not run PHP: {error}");

            EXECUTION_FAILED
        }
    }
}

/// `require_once '<autoload>'; exit(\Ripht\Runtime\ForkChild::main());` with the path
/// as a single-quoted PHP literal.
fn boot_code(autoload: &[u8]) -> Vec<u8> {
    let mut code = Vec::with_capacity(autoload.len() + 64);

    code.extend_from_slice(b"require_once '");

    for &byte in autoload {
        if byte == b'\\' || byte == b'\'' {
            code.push(b'\\');
        }

        code.push(byte);
    }

    code.extend_from_slice(b"'; exit(\\Ripht\\Runtime\\ForkChild::main());");

    code
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read};

    use super::*;

    const AUTOLOAD: &[u8] = b"/app/vendor/autoload.php";

    fn body_with(version: u8) -> Vec<u8> {
        let mut frame = encode_preamble(AUTOLOAD, None).expect("bounded");

        frame[7] = version;
        frame
    }

    #[test]
    fn a_preamble_round_trips() {
        let frame = encode_preamble(AUTOLOAD, Some(b"key-bytes")).expect("bounded");
        let preamble = read_preamble(&mut Cursor::new(frame)).expect("valid");

        assert_eq!(
            preamble,
            Preamble {
                autoload: AUTOLOAD.to_vec(),
                secret: Some(b"key-bytes".to_vec()),
            }
        );
    }

    #[test]
    fn no_secret_crosses_as_an_empty_field() {
        let frame = encode_preamble(AUTOLOAD, None).expect("bounded");

        assert_eq!(
            read_preamble(&mut Cursor::new(frame))
                .expect("valid")
                .secret,
            None
        );
    }

    /// The init frame PHP writes after the preamble must still be in the stream.
    #[test]
    fn reading_the_preamble_leaves_the_next_frame_unread() {
        let mut stream = encode_preamble(AUTOLOAD, None).expect("bounded");

        stream.extend_from_slice(b"\0\0\0\x04init");

        let mut cursor = Cursor::new(stream);
        read_preamble(&mut cursor).expect("valid");
        let mut rest = Vec::new();
        cursor.read_to_end(&mut rest).expect("read rest");

        assert_eq!(rest, b"\0\0\0\x04init");
    }

    #[test]
    fn a_wrong_version_is_refused() {
        assert!(matches!(
            read_preamble(&mut Cursor::new(body_with(2))),
            Err(PreambleError::Version(2))
        ));
    }

    #[test]
    fn a_wrong_magic_is_refused() {
        let mut frame = encode_preamble(AUTOLOAD, None).expect("bounded");

        frame[4] = b'X';

        assert!(matches!(
            read_preamble(&mut Cursor::new(frame)),
            Err(PreambleError::Magic)
        ));
    }

    #[test]
    fn an_over_long_body_is_refused_before_it_is_read() {
        let frame = u32::try_from(MAX_BODY_LENGTH + 1)
            .expect("small")
            .to_be_bytes();

        assert!(matches!(
            read_preamble(&mut Cursor::new(frame)),
            Err(PreambleError::Length(_))
        ));
    }

    #[test]
    fn a_truncated_or_padded_body_is_refused() {
        let mut truncated = encode_preamble(AUTOLOAD, None).expect("bounded");

        truncated.pop();

        assert!(matches!(
            read_preamble(&mut Cursor::new(truncated)),
            Err(PreambleError::Read(_))
        ));

        let mut padded = encode_preamble(AUTOLOAD, None).expect("bounded");
        let length = u32::from_be_bytes(padded[..4].try_into().expect("prefix")) + 1;

        padded[..4].copy_from_slice(&length.to_be_bytes());
        padded.push(0);

        assert!(matches!(
            read_preamble(&mut Cursor::new(padded)),
            Err(PreambleError::Layout)
        ));
    }

    #[test]
    fn an_empty_stream_is_refused() {
        assert!(matches!(
            read_preamble(&mut Cursor::new(Vec::new())),
            Err(PreambleError::Read(_))
        ));
    }

    #[test]
    fn an_over_bound_field_is_not_encoded() {
        assert!(encode_preamble(&[b'a'; MAX_AUTOLOAD_LENGTH + 1], None).is_err());
        assert!(encode_preamble(AUTOLOAD, Some(&[0; MAX_SECRET_LENGTH + 1])).is_err());
    }

    #[test]
    fn the_boot_code_quotes_the_path_as_a_php_literal() {
        assert_eq!(
            boot_code(br"/a'b\c/autoload.php"),
            br"require_once '/a\'b\\c/autoload.php'; exit(\Ripht\Runtime\ForkChild::main());"
        );
    }
}
