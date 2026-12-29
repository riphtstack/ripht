//! The SHA-256 text form and the link-directive digest every build record uses.

use sha2::{Digest, Sha256};

/// Returns whether `value` is 64 lowercase hexadecimal digits.
pub fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

/// The digest a link plan records for its directives: SHA-256 over each
/// directive followed by a newline.
pub fn directives_sha256(directives: &[String]) -> String {
    let mut digest = Sha256::new();

    for directive in directives {
        digest.update(directive);
        digest.update(b"\n");
    }

    format!("{:x}", digest.finalize())
}
