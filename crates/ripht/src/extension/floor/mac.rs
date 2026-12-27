//! Process-local HMAC-SHA256 message fingerprinting behind
//! `ripht_fingerprint_mint` and `ripht_fingerprint_verify`.
//!
//! PHP canonicalizes the message bytes; Rust holds only the secret key and the
//! MAC primitive. Two messages get different MAC input only because PHP encodes
//! them that way (one typed `json_encode` over the recursively key-sorted body);
//! this module MACs the exact bytes it is handed:
//!
//! - **HMAC-SHA256** (immune to length-extension attacks).
//! - **Constant-time verification** via `hmac::Mac::verify_slice` inside
//!   [`verify_with`].
//! - **Fail-closed with no default key:** until the host installs a
//!   [`FingerprintSecret`] via
//!   [`EngineProcess::fingerprint_secret`](super::EngineProcess::fingerprint_secret),
//!   both minting and verification refuse with `secret_unavailable`. Keys live
//!   only in process memory (and cross to forked PHP children over their
//!   private socket preamble, never via environment variables).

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
pub(crate) const MAX_TRANSFER_LENGTH: usize = 64;

#[derive(Debug, Default)]
pub(crate) struct FingerprintState {
    installed: OnceLock<FingerprintSecret>,
}

/// Secret key used by `ripht_fingerprint_mint` and `ripht_fingerprint_verify`.
///
/// Key bytes stay in process memory (and are transferred to forked PHP children
/// only over their private socket preamble). Its [`Debug`](fmt::Debug) output
/// prints only the key length, never the bytes.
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
    /// Generates a fresh 32-byte secret from the operating system CSPRNG.
    ///
    /// # Errors
    ///
    /// Returns [`SecretError::Random`] if the OS random source fails.
    pub fn ephemeral() -> Result<Self, SecretError> {
        let mut bytes = vec![0_u8; EPHEMERAL_LENGTH];

        getrandom::fill(&mut bytes).map_err(SecretError::Random)?;

        Ok(Self { bytes })
    }

    /// Loads a secret from a private key file on Unix, returning `Ok(None)` if
    /// `path` does not exist.
    ///
    /// File type and permission checks run against the open file descriptor to
    /// avoid TOCTOU races.
    ///
    /// # Errors
    ///
    /// Returns [`SecretError::NotRegularFile`] if `path` is not a regular file,
    /// [`SecretError::Permissive`] if group or world permission bits are set
    /// (must be `0600` or stricter), [`SecretError::Length`] if the file is
    /// shorter than 16 bytes or longer than 1,024 bytes, or [`SecretError::Read`]
    /// on I/O errors.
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
    pub(crate) fn from_transferred(bytes: Vec<u8>) -> Self {
        Self { bytes }
    }

    /// The key a fork child is sent: the bytes themselves when they fit in
    /// [`MAX_TRANSFER_LENGTH`], otherwise their SHA-256 digest, which HMAC-SHA256
    /// treats as the same key.
    fn transfer_key(&self) -> Vec<u8> {
        if self.bytes.len() <= MAX_TRANSFER_LENGTH {
            return self.bytes.clone();
        }

        Sha256::digest(&self.bytes).to_vec()
    }
}

/// Error returned when creating or installing a [`FingerprintSecret`].
#[derive(Debug)]
#[non_exhaustive]
pub enum SecretError {
    /// The operating system random source failed.
    Random(getrandom::Error),
    /// Opening or reading the key file failed.
    Read(io::Error),
    /// The key path is not a regular file.
    NotRegularFile,
    /// The key file grants group or world access (must be `0600` or stricter).
    Permissive {
        /// The file's Unix permission bits.
        mode: u32,
    },
    /// The key file size is outside the 16–1,024 byte bounds.
    Length {
        /// Number of bytes read (capped at `1025`).
        len: usize,
    },
    /// A fingerprint secret was already installed in this process.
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
impl FingerprintState {
    pub(crate) fn install(&self, secret: FingerprintSecret) -> Result<(), SecretError> {
        install_into(&self.installed, secret)
    }

    pub(crate) fn transfer_key(&self) -> Option<Vec<u8>> {
        self.installed.get().map(FingerprintSecret::transfer_key)
    }

    fn installed_secret(&self) -> Option<&[u8]> {
        self.installed.get().map(|secret| secret.bytes.as_slice())
    }

    pub(crate) fn mint(&self, body: &[u8]) -> Option<String> {
        mint_with(self.installed_secret(), body)
    }

    pub(crate) fn verify(&self, body: &[u8], fp: &str) -> VerifyOutcome {
        verify_with(self.installed_secret(), body, fp)
    }
}

fn install_into(
    slot: &OnceLock<FingerprintSecret>,
    secret: FingerprintSecret,
) -> Result<(), SecretError> {
    slot.set(secret).map_err(|_| SecretError::AlreadyInstalled)
}

/// Result of verifying an HMAC-SHA256 fingerprint tag.
#[derive(Debug, PartialEq, Eq)]
pub enum VerifyOutcome {
    /// The tag matches the computed HMAC-SHA256 of `body`.
    Valid,
    /// The tag does not match, is not valid hex, or has the wrong length.
    Invalid,
    /// No secret key is installed (fail-closed).
    SecretUnavailable,
}

/// Computes `HMAC-SHA256(secret, body)` as a lowercase hex string.
fn tag_hex(secret: &[u8], body: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts a key of any length");
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

/// Mints a lowercase hex HMAC-SHA256 tag for `body` using `secret`, returning
/// `None` if no secret is present.
pub fn mint_with(secret: Option<&[u8]>, body: &[u8]) -> Option<String> {
    secret.map(|secret| tag_hex(secret, body))
}

/// Verifies `fp` against `HMAC-SHA256(secret, body)` in constant time.
///
/// Returns [`VerifyOutcome::SecretUnavailable`] when `secret` is `None`, and
/// [`VerifyOutcome::Invalid`] when `fp` is not valid hex or does not match.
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

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const KEY: &[u8] = b"a-test-secret";

    /// A fresh owner has no secret, so it never falls back to a default MAC.
    #[test]
    fn mint_refuses_when_no_secret_is_installed() {
        let state = FingerprintState::default();

        assert_eq!(state.mint(b"canonical-body"), None);
        assert_eq!(
            state.verify(b"canonical-body", "deadbeef"),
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
