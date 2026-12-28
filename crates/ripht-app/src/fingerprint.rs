//! Content-based SHA-256 fingerprinting for discovered PHP projects.

use std::fmt;
use std::io::{self, Read};
use std::path::{Component, Path};

use sha2::{Digest, Sha256};

use crate::Entrypoints;

const DISCOVERY_SCHEMA: &[u8] = b"ripht-app-discovery-v3";
const HASH_BUFFER_SIZE: usize = 16 * 1024;
const _: () = assert!(size_of::<usize>() <= size_of::<u64>());

/// A SHA-256 digest of a discovered project's `composer.json` and entrypoints.
///
/// Use this fingerprint to detect when a project's manifest or entrypoint files
/// have changed—for example, to invalidate cached metadata or trigger a reload.
///
/// The digest covers:
/// - the exact bytes of `composer.json`,
/// - the project-relative declared and resolved paths of any discovered
///   console or web entrypoints, and
/// - the byte contents of those entrypoint scripts.
///
/// It deliberately excludes the absolute path to the project directory, so two
/// identical checkouts in different directories (or on different machines) produce
/// the same fingerprint.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct DiscoveryFingerprint(String);

impl DiscoveryFingerprint {
    pub(crate) fn calculate(composer: &[u8], root: &Path, entrypoints: &Entrypoints) -> Self {
        let mut digest = Sha256::new();

        update(&mut digest, DISCOVERY_SCHEMA);
        update(&mut digest, composer);

        if let Some((declared, resolved)) = entrypoints.console_paths() {
            update(&mut digest, b"console");
            update_relative_path(&mut digest, declared);
            update_resolved_path(&mut digest, root, resolved);
            update_file(&mut digest, resolved);
        }
        if let Some((declared_root, resolved_root, declared, resolved)) = entrypoints.web_paths() {
            update(&mut digest, b"web");
            update_relative_path(&mut digest, declared_root);
            update_resolved_path(&mut digest, root, resolved_root);
            update_relative_path(&mut digest, declared);
            update_resolved_path(&mut digest, root, resolved);
            update_file(&mut digest, resolved);
        }

        Self(format!("{:x}", digest.finalize()))
    }

    /// Returns the 64-character lowercase hexadecimal SHA-256 digest.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn update_resolved_path(digest: &mut Sha256, root: &Path, path: &Path) {
    match path.strip_prefix(root) {
        Ok(relative) => update_relative_path(digest, relative),
        Err(_) => update(digest, b"outside-project-root"),
    }
}

fn update_file(digest: &mut Sha256, path: &Path) {
    match hash_file(path) {
        Ok(file) => {
            update(digest, b"readable");
            update(digest, &file.length.to_be_bytes());
            update(digest, &file.sha256);
        }
        Err(_) => update(digest, b"unreadable"),
    }
}

impl fmt::Display for DiscoveryFingerprint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

fn update(digest: &mut Sha256, bytes: &[u8]) {
    digest.update((bytes.len() as u64).to_be_bytes());
    digest.update(bytes);
}

fn update_relative_path(digest: &mut Sha256, path: &Path) {
    update(digest, &(path.components().count() as u64).to_be_bytes());

    for component in path.components() {
        let Component::Normal(component) = component else {
            update(digest, b"invalid-component");
            continue;
        };
        let Some(component) = component.to_str() else {
            update(digest, b"invalid-utf8");
            continue;
        };

        update(digest, component.as_bytes());
    }
}

struct FileFingerprint {
    length: u64,
    sha256: [u8; 32],
}

fn hash_file(path: &Path) -> io::Result<FileFingerprint> {
    hash_reader(&mut std::fs::File::open(path)?)
}

fn hash_reader(reader: &mut impl Read) -> io::Result<FileFingerprint> {
    let mut sha256 = Sha256::new();
    let mut length = 0_u64;
    let mut buffer = [0_u8; HASH_BUFFER_SIZE];

    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }

        length = length
            .checked_add(read as u64)
            .ok_or_else(|| io::Error::other("entrypoint length exceeds u64"))?;
        sha256.update(&buffer[..read]);
    }

    Ok(FileFingerprint {
        length,
        sha256: sha256.finalize().into(),
    })
}

#[cfg(test)]
mod tests {
    use std::io::{self, Read};

    use super::*;

    struct SizedReader {
        remaining: usize,
        largest_request: usize,
    }

    impl Read for SizedReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.largest_request = self.largest_request.max(buffer.len());
            let read = self.remaining.min(buffer.len());
            buffer[..read].fill(b'x');
            self.remaining -= read;

            Ok(read)
        }
    }

    #[test]
    fn entrypoint_hashing_uses_a_fixed_buffer() {
        let mut reader = SizedReader {
            remaining: 4 * 1024 * 1024,
            largest_request: 0,
        };

        let fingerprint = hash_reader(&mut reader).expect("fingerprint");

        assert_eq!(fingerprint.length, 4 * 1024 * 1024);
        assert_eq!(reader.largest_request, HASH_BUFFER_SIZE);
    }
}
