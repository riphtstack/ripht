//! Operation fingerprint: a per-message MAC over a PHP-canonicalized wire body —
//! "OUR runtime minted this exact wire, unmodified." Rust holds ONLY the secret and
//! the MAC primitive; it never sees the wire's structure.
//!
//! Three properties make this security-critical, and each is enforced here:
//!
//! - **Keyed, length-extension-immune** — the MAC is HMAC-SHA256. A bare
//!   `hash(secret . body)` is forbidden (an attacker appends bytes and extends the
//!   digest without the secret); HMAC's nested construction is immune.
//! - **Constant-time verify** — [`verify`] recomputes the tag and compares through
//!   the `hmac` crate's [`Mac::verify_slice`], which is constant-time (via `subtle`).
//!   No `==` on the hex, which would leak a byte-by-byte early exit.
//! - **Fail-closed, no default secret** — the secret lives only in process memory,
//!   installed once by the host ([`install`]). Until one is installed, both mint and
//!   verify refuse (`secret_unavailable`). There is no hardcoded/default-secret
//!   fallback anywhere in this module, and the secret is never read from, or written
//!   to, the process environment.
//!
//! The secret is either [`FingerprintSecret::ephemeral`] (32 random bytes minted at
//! boot, the default) or, on Unix, `FingerprintSecret::from_key_file` (a private
//! key file).
//!
//! Injectivity of the MAC input is PHP's job (a single typed `json_encode` over the
//! recursively key-sorted body); this module MACs the exact bytes it is handed.

use std::fmt;
#[cfg(unix)]
use std::fs::File;
use std::io;
#[cfg(unix)]
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::path::Path;
use std::sync::OnceLock;

use hmac::{Hmac, Mac};
#[cfg(unix)]
use sha2::Digest;
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

/// The fewest bytes a key file may hold.
const MIN_KEY_FILE_LENGTH: usize = 16;

/// The most bytes a key file may hold.
const MAX_KEY_FILE_LENGTH: usize = 1024;

/// The number of random bytes an ephemeral secret holds.
const EPHEMERAL_LENGTH: usize = 32;

/// The longest key a fork child receives: SHA-256's block size. HMAC hashes any
/// longer key down to its 32-byte digest before use (RFC 2104 §2), so a longer
/// installed secret crosses as that digest and MACs identically.
#[cfg(unix)]
pub(crate) const MAX_TRANSFER_LENGTH: usize = 64;

/// The secret the process's natives mint and verify with, set once.
static INSTALLED: OnceLock<FingerprintSecret> = OnceLock::new();

/// The key the operation-fingerprint natives MAC with.
///
/// The bytes never leave process memory except to a fork child over its private
/// channel, and `Debug` never prints them.
pub struct FingerprintSecret {
    bytes: Vec<u8>,
}

impl fmt::Debug for FingerprintSecret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FingerprintSecret")
            .field("len", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

impl FingerprintSecret {
    /// Mints a fresh secret of 32 random bytes from the operating system.
    ///
    /// # Errors
    ///
    /// Returns [`SecretError::Random`] when the operating system's random source
    /// fails.
    pub fn ephemeral() -> Result<Self, SecretError> {
        let mut bytes = vec![0_u8; EPHEMERAL_LENGTH];

        getrandom::fill(&mut bytes).map_err(SecretError::Random)?;

        Ok(Self { bytes })
    }

    /// Reads a secret from a private key file, or `Ok(None)` when `path` does not
    /// exist.
    ///
    /// The file is checked through the descriptor that is read, so a replacement
    /// between check and read cannot slip past.
    ///
    /// # Errors
    ///
    /// Returns [`SecretError::NotRegularFile`] when `path` is not a regular file,
    /// [`SecretError::Permissive`] when its group or other permission bits are set,
    /// [`SecretError::Length`] when it holds fewer than 16 or more than 1024 bytes,
    /// and [`SecretError::Read`] when it cannot be opened or read.
    ///
    /// Unix only: the Windows key-file check (ACLs) comes later.
    #[cfg(unix)]
    pub fn from_key_file(path: &Path) -> Result<Option<Self>, SecretError> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(SecretError::Read(error)),
        };

        let metadata = file.metadata().map_err(SecretError::Read)?;

        if !metadata.is_file() {
            return Err(SecretError::NotRegularFile);
        }

        let mode = metadata.permissions().mode();

        if mode & 0o077 != 0 {
            return Err(SecretError::Permissive { mode: mode & 0o777 });
        }

        let mut bytes = Vec::with_capacity(MAX_KEY_FILE_LENGTH + 1);

        file.take(MAX_KEY_FILE_LENGTH as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(SecretError::Read)?;

        if !(MIN_KEY_FILE_LENGTH..=MAX_KEY_FILE_LENGTH).contains(&bytes.len()) {
            return Err(SecretError::Length { len: bytes.len() });
        }

        Ok(Some(Self { bytes }))
    }

    /// Wraps the key bytes a fork child received from its parent's preamble.
    #[cfg(unix)]
    pub(crate) fn from_transferred(bytes: Vec<u8>) -> Self {
        Self { bytes }
    }

    /// The key a fork child is sent: the bytes themselves when they fit in
    /// [`MAX_TRANSFER_LENGTH`], otherwise their SHA-256 digest, which HMAC-SHA256
    /// treats as the same key.
    #[cfg(unix)]
    fn transfer_key(&self) -> Vec<u8> {
        if self.bytes.len() <= MAX_TRANSFER_LENGTH {
            return self.bytes.clone();
        }

        Sha256::digest(&self.bytes).to_vec()
    }
}

/// Why a fingerprint secret could not be made or installed.
#[derive(Debug)]
#[non_exhaustive]
pub enum SecretError {
    /// The operating system's random source failed.
    Random(getrandom::Error),
    /// The key file could not be opened or read.
    Read(io::Error),
    /// The key file is not a regular file.
    NotRegularFile,
    /// The key file is readable, writable, or executable by group or others.
    Permissive {
        /// The file's permission bits.
        mode: u32,
    },
    /// The key file holds fewer than 16 or more than 1024 bytes.
    Length {
        /// The bytes read, capped one past the maximum.
        len: usize,
    },
    /// A secret is already installed in this process.
    AlreadyInstalled,
}

impl fmt::Display for SecretError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Random(error) => write!(formatter, "random source failed: {error}"),
            Self::Read(error) => write!(formatter, "key file could not be read: {error}"),
            Self::NotRegularFile => formatter.write_str("key file is not a regular file"),
            Self::Permissive { mode } => write!(
                formatter,
                "key file mode {mode:o} grants group or other access; it must be 0600 or stricter"
            ),
            Self::Length { len } => write!(
                formatter,
                "key file holds {len} bytes; it must hold {MIN_KEY_FILE_LENGTH} to {MAX_KEY_FILE_LENGTH}"
            ),
            Self::AlreadyInstalled => {
                formatter.write_str("a fingerprint secret is already installed")
            }
        }
    }
}

impl std::error::Error for SecretError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read(error) => Some(error),
            _ => None,
        }
    }
}

/// Installs the process's secret. The first install wins.
///
/// # Errors
///
/// Returns [`SecretError::AlreadyInstalled`] when a secret is already installed;
/// the installed secret is unchanged.
pub(crate) fn install(secret: FingerprintSecret) -> Result<(), SecretError> {
    install_into(&INSTALLED, secret)
}

fn install_into(
    slot: &OnceLock<FingerprintSecret>,
    secret: FingerprintSecret,
) -> Result<(), SecretError> {
    slot.set(secret).map_err(|_| SecretError::AlreadyInstalled)
}

/// The outcome of a verify. Kept distinct from a bare bool so the boundary can map a
/// missing secret and a bad MAC to different refusal reasons.
#[derive(Debug, PartialEq, Eq)]
pub enum VerifyOutcome {
    /// The fingerprint matches a fresh MAC of the body under the installed secret.
    Valid,
    /// The fingerprint does not match, is malformed, or is the wrong length.
    Invalid,
    /// No secret is installed — mint and verify both refuse (fail-closed).
    SecretUnavailable,
}

/// The installed secret as the key a fork child is sent, or `None` when no secret
/// is installed. At most [`MAX_TRANSFER_LENGTH`] bytes.
#[cfg(unix)]
pub(crate) fn transfer_key() -> Option<Vec<u8>> {
    INSTALLED.get().map(FingerprintSecret::transfer_key)
}

/// The installed secret's bytes, or `None` (fail-closed).
fn installed_secret() -> Option<&'static [u8]> {
    INSTALLED.get().map(|secret| secret.bytes.as_slice())
}

/// HMAC-SHA256(secret, body) as lowercase hex. `new_from_slice` is infallible for
/// HMAC (any key length is accepted); the `expect` documents that and never fires.
fn tag_hex(secret: &[u8], body: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts a key of any length");
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

/// Mint a fingerprint for `body` under an explicit secret. `None` secret → `None`
/// (fail-closed). Pure over its inputs, so mint's fail-closed rule is unit-testable.
pub fn mint_with(secret: Option<&[u8]>, body: &[u8]) -> Option<String> {
    secret.map(|secret| tag_hex(secret, body))
}

/// Verify `fp` against a fresh MAC of `body` under an explicit secret, constant-time.
/// `None` secret → [`VerifyOutcome::SecretUnavailable`] (fail-closed). A non-hex or
/// wrong-length `fp` is [`VerifyOutcome::Invalid`].
pub fn verify_with(secret: Option<&[u8]>, body: &[u8], fp: &str) -> VerifyOutcome {
    let Some(secret) = secret else {
        return VerifyOutcome::SecretUnavailable;
    };
    let Ok(expected) = hex::decode(fp) else {
        return VerifyOutcome::Invalid;
    };
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts a key of any length");
    mac.update(body);
    match mac.verify_slice(&expected) {
        Ok(()) => VerifyOutcome::Valid,
        Err(_) => VerifyOutcome::Invalid,
    }
}

/// Mint a fingerprint for `body` under the installed secret, or `None` when no
/// secret is installed (fail-closed).
pub fn mint(body: &[u8]) -> Option<String> {
    mint_with(installed_secret(), body)
}

/// Verify `fp` against `body` under the installed secret, constant-time and
/// fail-closed when no secret is installed.
pub fn verify(body: &[u8], fp: &str) -> VerifyOutcome {
    verify_with(installed_secret(), body, fp)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const KEY: &[u8] = b"a-test-secret";

    /// No test in this binary installs into the process slot, so the global path
    /// must refuse: a missing secret is never a default MAC.
    #[test]
    fn mint_refuses_when_no_secret_is_installed() {
        assert_eq!(mint(b"canonical-body"), None);
        assert_eq!(
            verify(b"canonical-body", "deadbeef"),
            VerifyOutcome::SecretUnavailable
        );
    }

    #[test]
    fn mint_and_verify_fail_closed_without_a_secret() {
        // No secret → mint yields nothing and verify refuses; never a default MAC.
        assert_eq!(mint_with(None, b"body"), None);
        assert_eq!(
            verify_with(None, b"body", "deadbeef"),
            VerifyOutcome::SecretUnavailable
        );
    }

    #[test]
    fn a_minted_fingerprint_verifies() {
        let fp = mint_with(Some(KEY), b"canonical-body").expect("secret present");
        assert_eq!(
            verify_with(Some(KEY), b"canonical-body", &fp),
            VerifyOutcome::Valid
        );
    }

    #[test]
    fn a_tampered_body_fails_verify() {
        let fp = mint_with(Some(KEY), b"canonical-body").expect("secret present");
        assert_eq!(
            verify_with(Some(KEY), b"canonical-body-EDITED", &fp),
            VerifyOutcome::Invalid
        );
    }

    #[test]
    fn the_wrong_secret_fails_verify() {
        let fp = mint_with(Some(KEY), b"canonical-body").expect("secret present");
        assert_eq!(
            verify_with(Some(b"a-different-secret"), b"canonical-body", &fp),
            VerifyOutcome::Invalid
        );
    }

    #[test]
    fn distinct_bodies_produce_distinct_tags() {
        // The MAC does not collide two distinct inputs (injectivity is PHP's canon,
        // but the MAC must not erase the distinction it is handed).
        let a = mint_with(Some(KEY), b"body-a").expect("secret present");
        let b = mint_with(Some(KEY), b"body-b").expect("secret present");
        assert_ne!(a, b);
    }

    #[test]
    fn a_malformed_fingerprint_is_invalid_not_a_panic() {
        assert_eq!(
            verify_with(Some(KEY), b"body", "not-hex-zzzz"),
            VerifyOutcome::Invalid
        );
        assert_eq!(verify_with(Some(KEY), b"body", ""), VerifyOutcome::Invalid);
    }

    #[test]
    fn an_ephemeral_secret_is_thirty_two_fresh_bytes() {
        let first = FingerprintSecret::ephemeral().expect("random source");
        let second = FingerprintSecret::ephemeral().expect("random source");

        assert_eq!(first.bytes.len(), EPHEMERAL_LENGTH);
        assert_ne!(first.bytes, second.bytes);
    }

    #[test]
    fn a_second_install_is_refused_and_the_first_stays() {
        let slot = OnceLock::new();
        let first = FingerprintSecret {
            bytes: b"first-secret-bytes".to_vec(),
        };
        let second = FingerprintSecret {
            bytes: b"second-secret-bytes".to_vec(),
        };

        assert!(install_into(&slot, first).is_ok());
        assert!(matches!(
            install_into(&slot, second),
            Err(SecretError::AlreadyInstalled)
        ));
        assert_eq!(
            slot.get().map(|secret| secret.bytes.as_slice()),
            Some(b"first-secret-bytes".as_slice())
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_short_secret_transfers_verbatim() {
        let secret = FingerprintSecret::from_transferred(KEY.to_vec());

        assert_eq!(secret.transfer_key(), KEY);
    }

    /// A key longer than the block size crosses as its digest, and the digest MACs
    /// exactly as the long key does, so a wire minted in the parent verifies in the
    /// child.
    #[cfg(unix)]
    #[test]
    fn a_long_secret_transfers_as_an_equivalent_digest() {
        let long = vec![7_u8; MAX_KEY_FILE_LENGTH];
        let transferred = FingerprintSecret::from_transferred(long.clone()).transfer_key();
        let fp = mint_with(Some(&long), b"canonical-body").expect("secret present");

        assert_eq!(transferred.len(), 32);
        assert_eq!(
            verify_with(Some(&transferred), b"canonical-body", &fp),
            VerifyOutcome::Valid
        );
    }

    #[cfg(unix)]
    fn key_file(dir: &tempfile::TempDir, bytes: &[u8], mode: u32) -> std::path::PathBuf {
        let path = dir.path().join("fingerprint.key");

        fs::write(&path, bytes).expect("write key file");
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).expect("chmod key file");

        path
    }

    #[cfg(unix)]
    #[test]
    fn key_file_readable_by_group_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = key_file(&dir, b"0123456789abcdef-key", 0o640);

        assert!(matches!(
            FingerprintSecret::from_key_file(&path),
            Err(SecretError::Permissive { mode: 0o640 })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn missing_key_file_is_none() {
        let dir = tempfile::tempdir().expect("tempdir");

        assert!(matches!(
            FingerprintSecret::from_key_file(&dir.path().join("absent.key")),
            Ok(None)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn private_key_file_is_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = key_file(&dir, b"0123456789abcdef-key", 0o600);
        let secret = FingerprintSecret::from_key_file(&path)
            .expect("readable")
            .expect("present");

        assert_eq!(secret.bytes, b"0123456789abcdef-key");
    }

    #[cfg(unix)]
    #[test]
    fn key_file_outside_the_length_bounds_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let short = key_file(&dir, b"too-short", 0o600);

        assert!(matches!(
            FingerprintSecret::from_key_file(&short),
            Err(SecretError::Length { len: 9 })
        ));

        let long = key_file(&dir, &[7_u8; MAX_KEY_FILE_LENGTH + 5], 0o600);

        assert!(matches!(
            FingerprintSecret::from_key_file(&long),
            Err(SecretError::Length { len }) if len == MAX_KEY_FILE_LENGTH + 1
        ));
    }

    #[cfg(unix)]
    #[test]
    fn key_path_that_is_a_directory_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");

        assert!(matches!(
            FingerprintSecret::from_key_file(dir.path()),
            Err(SecretError::NotRegularFile)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn secret_debug_does_not_print_bytes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = key_file(&dir, b"0123456789abcdef-key", 0o600);
        let secret = FingerprintSecret::from_key_file(&path)
            .expect("readable")
            .expect("present");
        let printed = format!("{secret:?} {secret:#?}");

        assert!(!printed.contains("0123456789abcdef"), "{printed}");
        assert!(!printed.contains("48, 49, 50"), "{printed}");
        assert!(!printed.contains(&hex::encode(b"0123")), "{printed}");
        assert!(printed.contains("FingerprintSecret"), "{printed}");
    }
}
