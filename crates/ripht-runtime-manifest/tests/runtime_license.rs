use std::fs;

use ripht_runtime_manifest::{
    ArtifactReferenceError, BuiltExtensions, LicenseManifestCreateError, LicenseManifestError,
    LicenseManifestProfileError, LicenseNoticesError, ProviderPin, RuntimeArtifactDigests,
    RuntimeArtifacts, RuntimeLicenseEntry, RuntimeLicenseManifest, RuntimeProfile,
    RuntimeProfileInput, RuntimeProvenance, RuntimeSapi, RuntimeTargetTriple, ThreadModel,
};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

fn tempdir() -> TempDir {
    let root = if cfg!(target_os = "macos") {
        std::path::PathBuf::from("/private/tmp")
    } else if cfg!(unix) {
        std::path::PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    tempfile::Builder::new().tempdir_in(root).unwrap()
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn provider() -> ProviderPin {
    ProviderPin::new(
        "static-php-cli",
        "3.0.0-alpha.1+ripht.1",
        RuntimeTargetTriple::new("aarch64-apple-darwin").unwrap(),
        "1".repeat(64),
    )
    .unwrap()
}

fn entry(name: &str, contents: &[u8]) -> RuntimeLicenseEntry {
    RuntimeLicenseEntry::new(name, "MIT", format!("{name}_LICENSE.txt"), digest(contents)).unwrap()
}

fn profile(fingerprint: &str) -> RuntimeProfile {
    RuntimeProfile::new(RuntimeProfileInput {
        runtime_fingerprint: fingerprint.into(),
        build_lock_sha256: "4".repeat(64),
        php_version: "8.5.14".into(),
        sapi: RuntimeSapi::Embed,
        thread_model: ThreadModel::Nts,
        target: RuntimeTargetTriple::new("aarch64-apple-darwin").unwrap(),
        extensions: BuiltExtensions::default(),
        artifacts: RuntimeArtifacts::new("prefix", "bin/worker", "bin/php").unwrap(),
        artifact_digests: RuntimeArtifactDigests::new("2".repeat(64), "3".repeat(64)).unwrap(),
        provenance: RuntimeProvenance::new("static-php-cli")
            .unwrap()
            .with_provider_version("3.0.0-alpha.1+ripht.1")
            .unwrap(),
    })
    .unwrap()
}

fn fixture() -> (TempDir, RuntimeProfile, RuntimeLicenseManifest) {
    let root = tempdir();
    fs::write(root.path().join("alpha_LICENSE.txt"), b"alpha notice").unwrap();
    fs::write(root.path().join("zeta_LICENSE.txt"), b"zeta notice").unwrap();
    let profile = profile("sha256:runtime-alpha");
    let manifest = RuntimeLicenseManifest::new(
        &profile,
        provider(),
        vec![
            entry("zeta", b"zeta notice"),
            entry("alpha", b"alpha notice"),
        ],
    )
    .unwrap();
    (root, profile, manifest)
}

#[test]
fn manifest_is_canonical_and_round_trips() {
    let (_, profile, manifest) = fixture();
    assert_eq!(manifest.artifacts()[0].artifact(), "alpha");
    assert_eq!(manifest.artifacts()[1].artifact(), "zeta");
    let json = manifest.to_json().unwrap();
    assert_eq!(RuntimeLicenseManifest::from_json(&json).unwrap(), manifest);
    let profile_sha256 = digest(profile.to_json().unwrap().as_bytes());
    let expected = format!(
        "{{\n  \"schema_version\": 2,\n  \"runtime_profile_sha256\": \"{profile_sha256}\",\n  \"provider\": {{\n    \"provider\": \"static-php-cli\",\n    \"version\": \"3.0.0-alpha.1+ripht.1\",\n    \"execution_target\": {{\n      \"triple\": \"aarch64-apple-darwin\"\n    }},\n    \"executable_sha256\": \"{}\"\n  }},\n  \"artifacts\": [\n    {{\n      \"artifact\": \"alpha\",\n      \"license\": \"MIT\",\n      \"notice\": \"alpha_LICENSE.txt\",\n      \"notice_sha256\": \"{}\"\n    }},\n    {{\n      \"artifact\": \"zeta\",\n      \"license\": \"MIT\",\n      \"notice\": \"zeta_LICENSE.txt\",\n      \"notice_sha256\": \"{}\"\n    }}\n  ]\n}}",
        "1".repeat(64),
        digest(b"alpha notice"),
        digest(b"zeta notice"),
    );
    assert_eq!(json, expected);
}

#[test]
fn manifest_rejects_duplicate_identities() {
    let profile = profile("sha256:runtime-alpha");
    let duplicate = RuntimeLicenseManifest::new(
        &profile,
        provider(),
        vec![entry("alpha", b"one"), entry("alpha", b"two")],
    )
    .unwrap_err();
    assert!(matches!(
        duplicate,
        LicenseManifestCreateError::Manifest(LicenseManifestError::DuplicateArtifact { .. })
    ));

    let duplicate_notice = RuntimeLicenseManifest::new(
        &profile,
        provider(),
        vec![
            RuntimeLicenseEntry::new("alpha", "MIT", "NOTICE.txt", "1".repeat(64)).unwrap(),
            RuntimeLicenseEntry::new("zeta", "MIT", "NOTICE.txt", "2".repeat(64)).unwrap(),
        ],
    )
    .unwrap_err();
    assert!(matches!(
        duplicate_notice,
        LicenseManifestCreateError::Manifest(LicenseManifestError::DuplicateNotice { .. })
    ));
}

#[test]
fn provider_pin_validates_each_identity_component() {
    let target = RuntimeTargetTriple::new("x86_64-unknown-linux-musl").unwrap();
    assert_eq!(target.as_str(), "x86_64-unknown-linux-musl");

    for (provider, version, digest, field) in [
        ("", "3.0.0", "1".repeat(64), "provider.provider"),
        ("static-php-cli", "", "1".repeat(64), "provider.version"),
        (
            "static-php-cli",
            "3.0.0",
            "short".into(),
            "provider.executable_sha256",
        ),
        (
            "static-php-cli",
            "3.0.0",
            "A".repeat(64),
            "provider.executable_sha256",
        ),
        (
            "static-php-cli\0",
            "3.0.0",
            "1".repeat(64),
            "provider.provider",
        ),
        (
            " static-php-cli",
            "3.0.0",
            "1".repeat(64),
            "provider.provider",
        ),
        (
            "static-php-cli",
            "3.0.0 ",
            "1".repeat(64),
            "provider.version",
        ),
    ] {
        let error = ProviderPin::new(provider, version, target.clone(), digest).unwrap_err();
        assert!(error.to_string().contains(field), "{field}: {error}");
    }

    for triple in [
        "linux-x86_64",
        "x86_64-UNKNOWN-linux-musl",
        "x86_64 unknown linux musl",
        "-unknown-linux-musl",
        "x86_64-unknown-linux-musl-",
        "x86_64--linux-musl",
    ] {
        assert!(matches!(
            RuntimeTargetTriple::new(triple),
            Err(ripht_runtime_manifest::RuntimeTargetTripleError { .. })
        ));
    }
}

#[test]
fn manifest_is_bound_to_one_runtime_profile() {
    let (_, original_profile, manifest) = fixture();
    let different_profile = profile("sha256:runtime-beta");

    manifest.ensure_runtime_profile(&original_profile).unwrap();
    assert!(matches!(
        manifest
            .ensure_runtime_profile(&different_profile)
            .unwrap_err(),
        LicenseManifestProfileError::DigestMismatch { .. }
    ));
}

#[test]
fn manifest_rejects_unknown_json_fields_at_every_layer() {
    let (_, _, manifest) = fixture();
    let original = serde_json::to_value(&manifest).unwrap();

    for path in ["manifest", "provider", "execution_target", "artifact"] {
        let mut value = original.clone();
        match path {
            "manifest" => &mut value,
            "provider" => &mut value["provider"],
            "execution_target" => &mut value["provider"]["execution_target"],
            "artifact" => &mut value["artifacts"][0],
            _ => unreachable!(),
        }
        .as_object_mut()
        .unwrap()
        .insert("unknown".into(), true.into());

        let error = RuntimeLicenseManifest::from_json(&value.to_string()).unwrap_err();
        assert!(
            error.to_string().contains("unknown field"),
            "accepted {path}"
        );
    }
}

#[test]
fn manifest_rejects_duplicate_json_fields_at_every_layer() {
    let (_, _, manifest) = fixture();
    let json = manifest.to_json().unwrap();
    let duplicates = [
        json.replacen(
            "\"schema_version\": 2",
            "\"schema_version\": 2,\n  \"schema_version\": 2",
            1,
        ),
        json.replacen(
            "\"provider\": \"static-php-cli\"",
            "\"provider\": \"static-php-cli\",\n    \"provider\": \"static-php-cli\"",
            1,
        ),
        json.replacen(
            "\"triple\": \"aarch64-apple-darwin\"",
            "\"triple\": \"aarch64-apple-darwin\",\n      \"triple\": \"aarch64-apple-darwin\"",
            1,
        ),
        json.replacen(
            "\"artifact\": \"alpha\"",
            "\"artifact\": \"alpha\",\n      \"artifact\": \"alpha\"",
            1,
        ),
    ];

    for duplicate in duplicates {
        assert!(matches!(
            RuntimeLicenseManifest::from_json(&duplicate).unwrap_err(),
            ripht_runtime_manifest::LicenseManifestJsonError::Json(_)
        ));
    }
}

#[test]
fn prior_schema_is_reported_before_required_current_fields() {
    for json in [
        r#"{"schema_version":1}"#,
        r#"{"schema_version":1,"runtime_profile_sha256":false}"#,
        r#"{"schema_version":1,"future_field":true}"#,
    ] {
        assert!(matches!(
            RuntimeLicenseManifest::from_json(json).unwrap_err(),
            ripht_runtime_manifest::LicenseManifestJsonError::Invalid(
                LicenseManifestError::UnsupportedSchemaVersion {
                    expected: 2,
                    found: 1
                }
            )
        ));
    }
}

#[test]
fn semantic_json_failures_are_typed_as_invalid() {
    let (_, _, manifest) = fixture();
    let original = serde_json::to_value(&manifest).unwrap();

    for (pointer, replacement) in [
        ("/runtime_profile_sha256", "A".repeat(64)),
        ("/provider/execution_target/triple", "not a triple".into()),
        ("/artifacts/0/notice", "../LICENSE".into()),
    ] {
        let mut value = original.clone();
        *value.pointer_mut(pointer).unwrap() = replacement.into();
        assert!(matches!(
            RuntimeLicenseManifest::from_json(&value.to_string()).unwrap_err(),
            ripht_runtime_manifest::LicenseManifestJsonError::Invalid(_)
        ));
    }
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
fn manifest_refuses_noncanonical_notice_references() {
    for reference in [
        "./LICENSE",
        "dir//LICENSE",
        "dir/./LICENSE",
        "dir/LICENSE/",
        r"dir\\LICENSE",
    ] {
        let error =
            RuntimeLicenseEntry::new("alpha", "MIT", reference, "1".repeat(64)).unwrap_err();
        assert!(matches!(
            error,
            LicenseManifestError::InvalidNotice(ArtifactReferenceError::NonCanonical)
        ));
    }

    let entry = RuntimeLicenseEntry::new("alpha", "MIT", "dir\\LICENSE", "1".repeat(64)).unwrap();
    assert_eq!(entry.notice().as_str(), "dir/LICENSE");

    let (_, _, manifest) = fixture();
    let mut value = serde_json::to_value(manifest).unwrap();
    value["artifacts"][0]["notice"] = "dir\\LICENSE".into();
    assert!(matches!(
        RuntimeLicenseManifest::from_json(&value.to_string()).unwrap_err(),
        ripht_runtime_manifest::LicenseManifestJsonError::Invalid(
            LicenseManifestError::InvalidNotice(ArtifactReferenceError::NonCanonical)
        )
    ));
}

#[test]
fn serialized_entries_must_already_be_canonical() {
    let (_, _, manifest) = fixture();
    let mut value = serde_json::to_value(&manifest).unwrap();
    value["artifacts"].as_array_mut().unwrap().reverse();

    let error = RuntimeLicenseManifest::from_json(&value.to_string()).unwrap_err();
    assert!(error.to_string().contains("not sorted"));
}

#[test]
fn serialized_digests_must_be_lowercase_sha256() {
    let (_, _, manifest) = fixture();

    for pointer in [
        "/runtime_profile_sha256",
        "/provider/executable_sha256",
        "/artifacts/0/notice_sha256",
    ] {
        let mut value = serde_json::to_value(&manifest).unwrap();
        *value.pointer_mut(pointer).unwrap() = "A".repeat(64).into();
        let error = RuntimeLicenseManifest::from_json(&value.to_string()).unwrap_err();
        assert!(error.to_string().contains("lowercase SHA-256"));
    }
}

// The walk to an absolute root starts at `/` on Unix and at its drive on Windows.
#[test]
fn complete_notice_bundle_passes() {
    let (root, profile, manifest) = fixture();
    manifest.ensure_notices(&profile, root.path()).unwrap();
}

#[test]
fn notice_bundle_rejects_a_different_runtime_profile() {
    let (root, _, manifest) = fixture();
    let different_profile = profile("sha256:runtime-beta");

    assert!(matches!(
        manifest
            .ensure_notices(&different_profile, root.path())
            .unwrap_err(),
        LicenseNoticesError::RuntimeProfile(LicenseManifestProfileError::DigestMismatch { .. })
    ));
}

// The walk to an absolute root starts at `/` on Unix and at its drive on Windows.
#[test]
fn nested_notice_bundle_passes() {
    let root = tempdir();
    fs::create_dir(root.path().join("licenses")).unwrap();
    fs::write(root.path().join("licenses/alpha.txt"), b"alpha notice").unwrap();
    let profile = profile("sha256:runtime-alpha");
    let manifest = RuntimeLicenseManifest::new(
        &profile,
        provider(),
        vec![
            RuntimeLicenseEntry::new(
                "alpha",
                "MIT",
                "licenses/alpha.txt",
                digest(b"alpha notice"),
            )
            .unwrap(),
        ],
    )
    .unwrap();

    manifest.ensure_notices(&profile, root.path()).unwrap();
}

#[test]
fn missing_or_nondirectory_notice_root_fails() {
    let parent = tempdir();
    let file = parent.path().join("notices.txt");
    fs::write(&file, b"not a directory").unwrap();
    let missing = parent.path().join("missing");
    let (_, profile, manifest) = fixture();

    for path in [file.as_path(), missing.as_path(), std::path::Path::new("")] {
        assert!(matches!(
            manifest.ensure_notices(&profile, path).unwrap_err(),
            LicenseNoticesError::UnsafeRoot { .. }
        ));
    }
}

// The walk to an absolute root starts at `/` on Unix and at its drive on Windows.
#[test]
fn missing_empty_extra_and_tampered_notices_fail() {
    let (root, profile, manifest) = fixture();

    fs::remove_file(root.path().join("alpha_LICENSE.txt")).unwrap();
    assert!(matches!(
        manifest.ensure_notices(&profile, root.path()).unwrap_err(),
        LicenseNoticesError::MissingNotice { .. }
    ));

    fs::write(root.path().join("alpha_LICENSE.txt"), b"").unwrap();
    assert!(matches!(
        manifest.ensure_notices(&profile, root.path()).unwrap_err(),
        LicenseNoticesError::EmptyNotice { .. }
    ));

    fs::write(root.path().join("alpha_LICENSE.txt"), b"alpha notice").unwrap();
    fs::write(root.path().join("stale_LICENSE.txt"), b"stale").unwrap();
    assert!(matches!(
        manifest.ensure_notices(&profile, root.path()).unwrap_err(),
        LicenseNoticesError::ExtraNotice { .. }
    ));

    fs::remove_file(root.path().join("stale_LICENSE.txt")).unwrap();
    fs::write(root.path().join("alpha_LICENSE.txt"), b"tampered").unwrap();
    assert!(matches!(
        manifest.ensure_notices(&profile, root.path()).unwrap_err(),
        LicenseNoticesError::DigestMismatch { .. }
    ));
}

#[cfg(unix)]
#[test]
fn symlinked_notice_fails() {
    use std::os::unix::fs::symlink;

    let (root, profile, manifest) = fixture();
    let outside_root = tempdir();
    let outside = outside_root.path().join("outside.txt");
    fs::write(&outside, b"alpha notice").unwrap();
    fs::remove_file(root.path().join("alpha_LICENSE.txt")).unwrap();
    symlink(outside, root.path().join("alpha_LICENSE.txt")).unwrap();

    assert!(matches!(
        manifest.ensure_notices(&profile, root.path()).unwrap_err(),
        LicenseNoticesError::UnsafeNotice { .. }
    ));
}

#[cfg(unix)]
#[test]
fn symlinked_notice_root_fails() {
    use std::os::unix::fs::symlink;

    let (root, profile, manifest) = fixture();
    let parent = tempdir();
    let linked = parent.path().join("notices");
    symlink(root.path(), &linked).unwrap();

    assert!(matches!(
        manifest.ensure_notices(&profile, &linked).unwrap_err(),
        LicenseNoticesError::UnsafeRoot { .. }
    ));
}

#[cfg(unix)]
#[test]
fn symlinked_parent_of_notice_root_fails() {
    use std::os::unix::fs::symlink;

    let (root, profile, manifest) = fixture();
    let parent = tempdir();
    let linked_parent = parent.path().join("generation");
    symlink(root.path().parent().unwrap(), &linked_parent).unwrap();
    let linked_root = linked_parent.join(root.path().file_name().unwrap());

    assert!(matches!(
        manifest.ensure_notices(&profile, &linked_root).unwrap_err(),
        LicenseNoticesError::UnsafeRoot { .. }
    ));
}

#[cfg(unix)]
#[test]
fn symlinked_notice_directory_fails() {
    use std::os::unix::fs::symlink;

    let root = tempdir();
    let outside = tempdir();
    fs::write(outside.path().join("alpha.txt"), b"alpha notice").unwrap();
    symlink(outside.path(), root.path().join("licenses")).unwrap();
    let profile = profile("sha256:runtime-alpha");
    let manifest = RuntimeLicenseManifest::new(
        &profile,
        provider(),
        vec![
            RuntimeLicenseEntry::new(
                "alpha",
                "MIT",
                "licenses/alpha.txt",
                digest(b"alpha notice"),
            )
            .unwrap(),
        ],
    )
    .unwrap();

    assert!(matches!(
        manifest.ensure_notices(&profile, root.path()).unwrap_err(),
        LicenseNoticesError::UnsafeNotice { .. }
    ));
}

#[cfg(unix)]
#[test]
fn concurrent_symlink_replacement_never_validates() {
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread;

    let parent = tempdir();
    let root = parent.path().join("notices");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("alpha_LICENSE.txt"), b"invalid notice").unwrap();
    fs::write(root.join("zeta_LICENSE.txt"), b"zeta notice").unwrap();
    let outside = parent.path().join("outside.txt");
    fs::write(&outside, b"alpha notice").unwrap();
    let profile = profile("sha256:runtime-alpha");
    let manifest = RuntimeLicenseManifest::new(
        &profile,
        provider(),
        vec![
            entry("alpha", b"alpha notice"),
            entry("zeta", b"zeta notice"),
        ],
    )
    .unwrap();
    let running = Arc::new(AtomicBool::new(true));
    let writer_running = Arc::clone(&running);
    let successful_symlinks = Arc::new(AtomicUsize::new(0));
    let writer_successful_symlinks = Arc::clone(&successful_symlinks);
    let started = Arc::new(Barrier::new(2));
    let writer_started = Arc::clone(&started);
    let notice = root.join("alpha_LICENSE.txt");
    let writer = thread::spawn(move || {
        loop {
            let _ = fs::remove_file(&notice);
            if symlink(&outside, &notice).is_ok() {
                writer_successful_symlinks.fetch_add(1, Ordering::Relaxed);
                break;
            }
        }
        writer_started.wait();
        while writer_running.load(Ordering::Relaxed) {
            let _ = fs::remove_file(&notice);
            let _ = fs::write(&notice, b"invalid notice");
            let _ = fs::remove_file(&notice);
            if symlink(&outside, &notice).is_ok() {
                writer_successful_symlinks.fetch_add(1, Ordering::Relaxed);
            }
        }
        let _ = fs::remove_file(&notice);
        fs::write(notice, b"invalid notice").unwrap();
    });

    started.wait();
    let mut unexpected_success = false;
    for _ in 0..1_000 {
        unexpected_success |= manifest.ensure_notices(&profile, &root).is_ok();
    }

    running.store(false, Ordering::Relaxed);
    writer.join().unwrap();
    assert!(!unexpected_success);
    assert!(successful_symlinks.load(Ordering::Relaxed) > 0);
}

#[test]
fn a_generated_license_manifest_round_trips_byte_for_byte() {
    let generated = include_str!("fixtures/ripht-licenses.json");
    let manifest = RuntimeLicenseManifest::from_json(generated).unwrap();

    assert_eq!(manifest.to_json().unwrap(), generated);
}

/// Makes `link` a junction to the directory `target`, waiting at most 30 s.
#[cfg(windows)]
fn junction(link: &std::path::Path, target: &std::path::Path) {
    use std::time::{Duration, Instant};

    let mut child = std::process::Command::new("cmd.exe")
        .arg("/d")
        .arg("/c")
        .arg("mklink")
        .arg("/J")
        .arg(link)
        .arg(target)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "mklink /J {} failed", link.display());
            return;
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            panic!("mklink /J {} did not finish within 30 s", link.display());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(windows)]
#[test]
fn a_junction_on_the_way_to_or_inside_the_notice_root_fails() {
    let (root, profile, manifest) = fixture();
    let parent = tempdir();
    let linked_root = parent.path().join("notices");
    junction(&linked_root, root.path());
    let linked_parent = parent.path().join("generation");
    junction(&linked_parent, root.path().parent().unwrap());

    manifest.ensure_notices(&profile, root.path()).unwrap();
    for path in [
        linked_root.clone(),
        linked_parent.join(root.path().file_name().unwrap()),
    ] {
        assert!(matches!(
            manifest.ensure_notices(&profile, &path).unwrap_err(),
            LicenseNoticesError::UnsafeRoot { .. }
        ));
    }

    let outside = tempdir();
    junction(&root.path().join("licenses"), outside.path());
    assert!(matches!(
        manifest.ensure_notices(&profile, root.path()).unwrap_err(),
        LicenseNoticesError::UnsafeNotice { .. }
    ));
}
