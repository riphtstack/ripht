use std::fs;

use ripht_runtime_manifest::{
    LicenseBundleError, LicenseManifestError, ProviderPin, RuntimeLicenseEntry,
    RuntimeLicenseManifest, RuntimeTarget,
};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn provider() -> ProviderPin {
    ProviderPin::new(
        "static-php-cli",
        "3.0.0-alpha.1+ripht.1",
        RuntimeTarget::new("macos", "aarch64").unwrap(),
        "1".repeat(64),
    )
    .unwrap()
}

fn entry(name: &str, contents: &[u8]) -> RuntimeLicenseEntry {
    RuntimeLicenseEntry::new(name, "MIT", format!("{name}_LICENSE.txt"), digest(contents)).unwrap()
}

fn fixture() -> (TempDir, RuntimeLicenseManifest) {
    let root = TempDir::new().unwrap();
    fs::write(root.path().join("alpha_LICENSE.txt"), b"alpha notice").unwrap();
    fs::write(root.path().join("zeta_LICENSE.txt"), b"zeta notice").unwrap();
    let manifest = RuntimeLicenseManifest::new(
        provider(),
        vec![
            entry("zeta", b"zeta notice"),
            entry("alpha", b"alpha notice"),
        ],
    )
    .unwrap();
    (root, manifest)
}

#[test]
fn manifest_is_canonical_and_round_trips() {
    let (_, manifest) = fixture();
    assert_eq!(manifest.artifacts()[0].artifact(), "alpha");
    assert_eq!(manifest.artifacts()[1].artifact(), "zeta");
    let json = manifest.to_json().unwrap();
    assert_eq!(RuntimeLicenseManifest::from_json(&json).unwrap(), manifest);
    assert!(json.find("alpha").unwrap() < json.find("zeta").unwrap());
}

#[test]
fn provider_and_manifest_reject_unstable_identity() {
    let error = ProviderPin::new(
        "static-php-cli",
        "",
        RuntimeTarget::new("linux", "x86_64").unwrap(),
        "not-a-digest",
    )
    .unwrap_err();
    assert!(matches!(error, LicenseManifestError::EmptyField { .. }));

    let duplicate = RuntimeLicenseManifest::new(
        provider(),
        vec![entry("alpha", b"one"), entry("alpha", b"two")],
    )
    .unwrap_err();
    assert!(matches!(
        duplicate,
        LicenseManifestError::DuplicateArtifact { .. }
    ));

    let duplicate_notice = RuntimeLicenseManifest::new(
        provider(),
        vec![
            RuntimeLicenseEntry::new("alpha", "MIT", "NOTICE.txt", "1".repeat(64)).unwrap(),
            RuntimeLicenseEntry::new("zeta", "MIT", "NOTICE.txt", "2".repeat(64)).unwrap(),
        ],
    )
    .unwrap_err();
    assert!(matches!(
        duplicate_notice,
        LicenseManifestError::DuplicateNotice { .. }
    ));
}

#[test]
fn manifest_refuses_unsafe_notice_references() {
    for reference in ["../LICENSE", "/tmp/LICENSE", "C:\\LICENSE"] {
        let error =
            RuntimeLicenseEntry::new("alpha", "MIT", reference, "1".repeat(64)).unwrap_err();
        assert!(
            matches!(error, LicenseManifestError::InvalidNotice(_)),
            "accepted {reference}"
        );
    }
}

#[test]
fn serialized_entries_must_already_be_canonical() {
    let (_, manifest) = fixture();
    let mut value = serde_json::to_value(&manifest).unwrap();
    value["artifacts"].as_array_mut().unwrap().reverse();

    let error = RuntimeLicenseManifest::from_json(&value.to_string()).unwrap_err();
    assert!(error.to_string().contains("not sorted"));
}

#[test]
fn complete_notice_bundle_passes() {
    let (root, manifest) = fixture();
    manifest.validate_bundle(root.path()).unwrap();
}

#[test]
fn missing_empty_extra_and_tampered_notices_fail() {
    let (root, manifest) = fixture();

    fs::remove_file(root.path().join("alpha_LICENSE.txt")).unwrap();
    assert!(matches!(
        manifest.validate_bundle(root.path()).unwrap_err(),
        LicenseBundleError::MissingNotice { .. }
    ));

    fs::write(root.path().join("alpha_LICENSE.txt"), b"").unwrap();
    assert!(matches!(
        manifest.validate_bundle(root.path()).unwrap_err(),
        LicenseBundleError::EmptyNotice { .. }
    ));

    fs::write(root.path().join("alpha_LICENSE.txt"), b"alpha notice").unwrap();
    fs::write(root.path().join("stale_LICENSE.txt"), b"stale").unwrap();
    assert!(matches!(
        manifest.validate_bundle(root.path()).unwrap_err(),
        LicenseBundleError::ExtraNotice { .. }
    ));

    fs::remove_file(root.path().join("stale_LICENSE.txt")).unwrap();
    fs::write(root.path().join("alpha_LICENSE.txt"), b"tampered").unwrap();
    assert!(matches!(
        manifest.validate_bundle(root.path()).unwrap_err(),
        LicenseBundleError::DigestMismatch { .. }
    ));
}

#[cfg(unix)]
#[test]
fn symlinked_notice_fails() {
    use std::os::unix::fs::symlink;

    let (root, manifest) = fixture();
    let outside = root.path().join("outside.txt");
    fs::write(&outside, b"alpha notice").unwrap();
    fs::remove_file(root.path().join("alpha_LICENSE.txt")).unwrap();
    symlink(outside, root.path().join("alpha_LICENSE.txt")).unwrap();

    assert!(matches!(
        manifest.validate_bundle(root.path()).unwrap_err(),
        LicenseBundleError::UnsafeNotice { .. }
    ));
}

#[cfg(unix)]
#[test]
fn symlinked_notice_root_fails() {
    use std::os::unix::fs::symlink;

    let (root, manifest) = fixture();
    let parent = TempDir::new().unwrap();
    let linked = parent.path().join("notices");
    symlink(root.path(), &linked).unwrap();

    assert!(matches!(
        manifest.validate_bundle(&linked).unwrap_err(),
        LicenseBundleError::UnsafeRoot { .. }
    ));
}
