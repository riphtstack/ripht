//! Operation fingerprint (P4 #7): a per-message MAC over a PHP-canonicalized wire
//! body — "OUR runtime minted this exact wire, unmodified." Rust holds ONLY the
//! per-install secret and the MAC primitive; it never sees the wire's structure.
//!
//! Three properties make this security-critical, and each is enforced here:
//!
//! - **Keyed, length-extension-immune** — the MAC is HMAC-SHA256. A bare
//!   `hash(secret . body)` is forbidden (an attacker appends bytes and extends the
//!   digest without the secret); HMAC's nested construction is immune.
//! - **Constant-time verify** — [`verify`] recomputes the tag and compares through
//!   the `hmac` crate's [`Mac::verify_slice`], which is constant-time (via `subtle`).
//!   No `==` on the hex, which would leak a byte-by-byte early exit.
//! - **Fail-closed, no default secret** — the secret is read from the environment
//!   ([`SECRET_ENV`]); unset or empty means NO secret, and both mint and verify
//!   refuse (`SecretUnavailable`). There is no hardcoded/default-secret fallback
//!   anywhere in this module — a missing secret refuses every `fp`-required crossing.
//!
//! Injectivity of the MAC input is PHP's job (a single typed `json_encode` over the
//! recursively key-sorted body); this module MACs the exact bytes it is handed.

use hmac::{Hmac, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

/// The environment variable holding the per-install fingerprint secret. In the real
/// path this is loaded from a 0600 key file by `crates/ripht` and crosses to the fork
/// child over the private socketpair; the sandbox host inherits it through process
/// env. Unset or empty is the fail-closed state.
pub const SECRET_ENV: &str = "RIPHT_FP_SECRET";

/// The outcome of a verify. Kept distinct from a bare bool so the boundary can map a
/// missing secret and a bad MAC to different refusal reasons.
#[derive(Debug, PartialEq, Eq)]
pub enum VerifyOutcome {
    /// The fingerprint matches a fresh MAC of the body under the loaded secret.
    Valid,
    /// The fingerprint does not match, is malformed, or is the wrong length.
    Invalid,
    /// No secret is loaded — mint and verify both refuse (fail-closed).
    SecretUnavailable,
}

/// Interpret an environment value as a secret: unset (`None`) or empty is NO secret.
/// Pure, so the fail-closed rule is unit-testable without touching process env.
pub fn secret_from_env_value(value: Option<String>) -> Option<Vec<u8>> {
    match value {
        Some(raw) if !raw.is_empty() => Some(raw.into_bytes()),
        _ => None,
    }
}

/// Load the per-install secret from the environment, or `None` (fail-closed).
pub fn load_secret() -> Option<Vec<u8>> {
    secret_from_env_value(std::env::var(SECRET_ENV).ok())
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

/// Mint a fingerprint for `body` under the environment secret, or `None` when no
/// secret is loaded (fail-closed).
pub fn mint(body: &[u8]) -> Option<String> {
    mint_with(load_secret().as_deref(), body)
}

/// Verify `fp` against `body` under the environment secret, constant-time and
/// fail-closed when no secret is loaded.
pub fn verify(body: &[u8], fp: &str) -> VerifyOutcome {
    verify_with(load_secret().as_deref(), body, fp)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &[u8] = b"a-test-secret";

    #[test]
    fn empty_or_unset_env_is_no_secret() {
        // Fail-closed at the source: unset and empty both mean NO secret.
        assert_eq!(secret_from_env_value(None), None);
        assert_eq!(secret_from_env_value(Some(String::new())), None);
        assert_eq!(
            secret_from_env_value(Some("k".to_string())),
            Some(b"k".to_vec())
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
}
