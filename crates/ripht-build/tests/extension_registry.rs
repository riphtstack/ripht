#![cfg(unix)]

//! Typed PHP extension records: selection, version, digest, unsupported and
//! tamper refusals, reproducibility, and the loaded-extension probe.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use ripht_build::{
    BuildSapi, PackageSourcePolicy, RESOLVED_BUILD_LOCK_SCHEMA_VERSION,
    RUNTIME_RECIPE_SCHEMA_VERSION, ResolvedArtifact, ResolvedArtifactKind, RuntimeBuildLock,
    RuntimeBuildLockCreateError, RuntimeBuildLockError, RuntimeBuildLockJsonError,
    RuntimeBuildLockProfileError, RuntimeRecipe, StaticPhpCliOutput, StaticPhpCliOutputReadError,
    StaticPhpCliPlatformInputs, StaticPhpCliPrefixError, materialize_static_php_cli_prefix,
    read_static_php_cli_output,
};
use ripht_runtime_manifest::{
    BuiltExtension, BuiltExtensions, ExtensionArtifact, ExtensionInputs, ExtensionOrigin,
    ExtensionSource, PhpExtensionName, ProviderPin, REQUIRED_PHP_HEADERS,
    RUNTIME_PROFILE_SCHEMA_VERSION, RuntimeArtifactDigests, RuntimeArtifacts, RuntimeProfile,
    RuntimeProfileError, RuntimeProfileInput, RuntimeProfileJsonError, RuntimeProvenance,
    RuntimeSapi, RuntimeTargetTriple, ThreadModel,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::{TempDir, tempdir};

const PHP_VERSION: &str = "8.5.14";
const PROVIDER_VERSION: &str = "3.0.0-alpha1+ripht.1";
const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const IGBINARY_ARCHIVE: &[u8] = b"igbinary source";
const IGBINARY_URL: &str = "https://example.com/igbinary-3.2.16.tgz";

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn target_environment() -> &'static str {
    if cfg!(target_env = "musl") {
        "musl"
    } else if cfg!(target_env = "gnu") {
        "gnu"
    } else {
        ""
    }
}

fn host() -> (&'static str, &'static str) {
    match (
        std::env::consts::ARCH,
        std::env::consts::OS,
        target_environment(),
    ) {
        ("aarch64", "macos", _) => ("aarch64-apple-darwin", "macos-aarch64"),
        ("x86_64", "macos", _) => ("x86_64-apple-darwin", "macos-x86_64"),
        ("aarch64", "linux", "musl") => ("aarch64-unknown-linux-musl", "linux-aarch64"),
        ("x86_64", "linux", "musl") => ("x86_64-unknown-linux-musl", "linux-x86_64"),
        ("aarch64", "linux", _) => ("aarch64-unknown-linux-gnu", "linux-aarch64"),
        ("x86_64", "linux", _) => ("x86_64-unknown-linux-gnu", "linux-x86_64"),
        _ => panic!("unsupported test target"),
    }
}

fn name(value: &str) -> PhpExtensionName {
    PhpExtensionName::new(value).unwrap()
}

/// Requests `zlib` from the baseline and `igbinary` explicitly.
fn recipe() -> RuntimeRecipe {
    RuntimeRecipe::builder(
        PHP_VERSION,
        RuntimeTargetTriple::new(host().0).unwrap(),
        ExtensionInputs {
            baseline: vec!["zlib".into()],
            explicit_additions: vec!["igbinary".into()],
            ..ExtensionInputs::new()
        }
        .resolve()
        .unwrap(),
    )
    .sapi(BuildSapi::Embed)
    .package_source_policy(PackageSourcePolicy::SourceOnly)
    .build()
    .unwrap()
}

fn provider() -> ProviderPin {
    ProviderPin::new(
        "static-php-cli",
        PROVIDER_VERSION,
        RuntimeTargetTriple::new(host().0).unwrap(),
        DIGEST,
    )
    .unwrap()
}

/// Writes a provider workspace whose static closure is `curl`, `igbinary`, and
/// `zlib`. `curl` is requested by nothing, `zlib` is a PHP-bundled extension, and
/// `igbinary` carries its own downloaded artifact.
fn write_workspace(root: &Path) {
    fs::create_dir_all(root.join("buildroot")).unwrap();
    fs::create_dir_all(root.join("downloads")).unwrap();
    write_manifest(
        root,
        &json!([
            {"name":"php", "type":"target", "artifact":"php-src"},
            {"name":"zlib", "type":"library", "artifact":"zlib"},
            {"name":"ext-zlib", "type":"php-extension", "artifact":null},
            {"name":"ext-curl", "type":"php-extension", "artifact":null},
            {"name":"ext-igbinary", "type":"php-extension", "artifact":"igbinary"}
        ]),
        &json!(["curl", "igbinary", "zlib"]),
    );
    fs::write(root.join("downloads/php.tar.xz"), b"php source").unwrap();
    fs::write(root.join("downloads/zlib.tar.gz"), b"zlib source").unwrap();
    fs::write(root.join("downloads/igbinary.tgz"), IGBINARY_ARCHIVE).unwrap();
    write_cache(root, Some("3.2.16"));
}

fn write_manifest(root: &Path, packages: &Value, static_extensions: &Value) {
    fs::write(
        root.join("buildroot/build-manifest.json"),
        serde_json::to_vec_pretty(&json!({
            "schema-version": 1,
            "spc-version": "3.0.0-alpha1",
            "target": {
                "platform": host().1,
                "libc": host().0.contains("-linux-").then(|| {
                    if host().0.ends_with("-musl") { "musl" } else { "glibc" }
                }),
            },
            "packages": packages,
            "targets": {"php": {
                "version": PHP_VERSION,
                "thread-safety": "nts",
                "sapis": ["embed"],
                "extensions": {
                    "all": static_extensions,
                    "static": static_extensions,
                    "shared": []
                }
            }}
        }))
        .unwrap(),
    )
    .unwrap();
}

fn write_cache(root: &Path, igbinary_version: Option<&str>) {
    let mut igbinary = json!({
        "cache_type": "archive",
        "filename": "igbinary.tgz",
        "config": {"url": IGBINARY_URL},
        "downloader": "StaticPHP\\Artifact\\Downloader\\Type\\Url"
    });
    if let Some(version) = igbinary_version {
        igbinary["version"] = json!(version);
    }
    fs::write(
        root.join("downloads/.cache.json"),
        serde_json::to_vec_pretty(&json!({
            "php-src": {"source": {
                "cache_type": "archive",
                "filename": "php.tar.xz",
                "version": PHP_VERSION,
                "config": {"domain": "https://www.php.net"},
                "downloader": "StaticPHP\\Artifact\\Downloader\\Type\\PhpRelease"
            }},
            "zlib": {"source": {
                "cache_type": "archive",
                "filename": "zlib.tar.gz",
                "version": "1.3.2",
                "config": {"repo": "madler/zlib"},
                "downloader": "StaticPHP\\Artifact\\Downloader\\Type\\GitHubRelease"
            }},
            "igbinary": {"source": igbinary}
        }))
        .unwrap(),
    )
    .unwrap();
}

fn read_output(root: &Path) -> StaticPhpCliOutput {
    read_static_php_cli_output(&recipe(), root).unwrap()
}

fn lock_from(output: &StaticPhpCliOutput) -> RuntimeBuildLock {
    RuntimeBuildLock::new_with_resolved_extensions(
        &recipe(),
        provider(),
        output.resolved_extensions().clone(),
        output.artifacts().to_vec(),
    )
    .unwrap()
}

fn record<'a>(output: &'a StaticPhpCliOutput, extension: &str) -> &'a BuiltExtension {
    output
        .resolved_extensions()
        .iter()
        .find(|record| record.name() == extension)
        .unwrap()
}

#[test]
fn selection_labels_requested_sources_and_closure_only_additions() {
    let workspace = tempdir().unwrap();
    write_workspace(workspace.path());
    let output = read_output(workspace.path());

    assert_eq!(
        output
            .resolved_extensions()
            .iter()
            .map(|record| (record.name().as_str(), record.sources().to_vec()))
            .collect::<Vec<_>>(),
        vec![
            ("curl", vec![ExtensionSource::Dependency]),
            ("igbinary", vec![ExtensionSource::Explicit]),
            ("zlib", vec![ExtensionSource::Baseline]),
        ]
    );
}

#[test]
fn version_is_php_for_bundled_extensions_and_the_recorded_one_for_third_party() {
    let workspace = tempdir().unwrap();
    write_workspace(workspace.path());
    let output = read_output(workspace.path());

    for bundled in ["curl", "zlib"] {
        let record = record(&output, bundled);
        assert_eq!(record.origin(), ExtensionOrigin::Builtin);
        assert_eq!(record.version(), Some(PHP_VERSION));
        assert!(record.artifact().is_none());
    }
    let igbinary = record(&output, "igbinary");
    assert_eq!(igbinary.origin(), ExtensionOrigin::ThirdParty);
    assert_eq!(igbinary.version(), Some("3.2.16"));

    write_cache(workspace.path(), None);
    let unversioned = read_output(workspace.path());
    assert_eq!(record(&unversioned, "igbinary").version(), None);
}

#[test]
fn third_party_artifact_pins_the_digest_and_location_the_lock_holds() {
    let workspace = tempdir().unwrap();
    write_workspace(workspace.path());
    let output = read_output(workspace.path());
    let lock = lock_from(&output);

    let igbinary = record(&output, "igbinary").artifact().unwrap();
    assert_eq!(igbinary.sha256(), sha256(IGBINARY_ARCHIVE));
    assert_eq!(igbinary.location(), IGBINARY_URL);
    let locked = lock
        .artifacts()
        .iter()
        .find(|artifact| artifact.name() == "igbinary")
        .unwrap();
    assert_eq!(locked.sha256(), igbinary.sha256());
    assert_eq!(locked.location(), igbinary.location());
    assert!(record(&output, "zlib").artifact().is_none());
    lock.validate_recipe(&recipe()).unwrap();
}

#[test]
fn unsupported_selections_are_refused() {
    let workspace = tempdir().unwrap();
    write_workspace(workspace.path());
    let requests_redis = RuntimeRecipe::builder(
        PHP_VERSION,
        RuntimeTargetTriple::new(host().0).unwrap(),
        ExtensionInputs {
            baseline: vec!["redis".into()],
            ..ExtensionInputs::new()
        }
        .resolve()
        .unwrap(),
    )
    .sapi(BuildSapi::Embed)
    .build()
    .unwrap();
    assert!(matches!(
        read_static_php_cli_output(&requests_redis, workspace.path()).unwrap_err(),
        StaticPhpCliOutputReadError::MissingRecipeExtension { extension } if extension == "redis"
    ));

    let packages = json!([
        {"name":"php", "type":"target", "artifact":"php-src"},
        {"name":"zlib", "type":"library", "artifact":"zlib"},
        {"name":"ext-zlib", "type":"php-extension", "artifact":null},
        {"name":"ext-igbinary", "type":"php-extension", "artifact":"igbinary"}
    ]);
    write_manifest(
        workspace.path(),
        &packages,
        &json!(["curl", "igbinary", "zlib"]),
    );
    assert!(matches!(
        read_static_php_cli_output(&recipe(), workspace.path()).unwrap_err(),
        StaticPhpCliOutputReadError::InvalidManifest { .. }
    ));

    for bad_name in ["ext-Zlib", "noprefix"] {
        let packages = json!([
            {"name":"php", "type":"target", "artifact":"php-src"},
            {"name":"zlib", "type":"library", "artifact":"zlib"},
            {"name": bad_name, "type":"php-extension", "artifact":null},
            {"name":"ext-igbinary", "type":"php-extension", "artifact":"igbinary"}
        ]);
        write_manifest(workspace.path(), &packages, &json!(["igbinary", "zlib"]));
        assert!(
            matches!(
                read_static_php_cli_output(&recipe(), workspace.path()).unwrap_err(),
                StaticPhpCliOutputReadError::InvalidManifest { .. }
            ),
            "{bad_name}"
        );
    }
}

#[test]
fn a_requested_extension_cannot_carry_the_dependency_source() {
    let json = recipe().to_json().unwrap();
    let forged = json.replacen("\"baseline\"", "\"dependency\"", 1);

    assert_ne!(forged, json);
    assert!(RuntimeRecipe::from_json(&forged).is_err());
}

#[test]
fn recipe_bytes_do_not_change_with_the_extension_records() {
    let json = recipe().to_json().unwrap();

    assert_eq!(RUNTIME_RECIPE_SCHEMA_VERSION, 1);
    assert!(json.contains("\"schema_version\": 1"));
    assert!(json.contains("\"name\": \"igbinary\""));
    assert!(!json.contains("origin"));
    assert_eq!(RuntimeRecipe::from_json(&json).unwrap(), recipe());
}

#[test]
fn a_lock_refuses_an_extension_artifact_it_does_not_hold() {
    let workspace = tempdir().unwrap();
    write_workspace(workspace.path());
    let output = read_output(workspace.path());
    let lock = lock_from(&output);

    let mut forged: Value = serde_json::from_str(&lock.to_json().unwrap()).unwrap();
    forged["resolved_extensions"][1]["artifact"]["sha256"] = json!("f".repeat(64));
    assert!(matches!(
        RuntimeBuildLock::from_json(&forged.to_string()).unwrap_err(),
        RuntimeBuildLockJsonError::Invalid(RuntimeBuildLockError::ExtensionArtifactNotLocked {
            extension,
        }) if extension == "igbinary"
    ));

    let unlocked = BuiltExtension::third_party(
        name("igbinary"),
        [ExtensionSource::Explicit],
        None,
        ExtensionArtifact::new("e".repeat(64), IGBINARY_URL).unwrap(),
    )
    .unwrap();
    let closure = BuiltExtensions::new([
        record(&output, "zlib").clone(),
        record(&output, "curl").clone(),
        unlocked,
    ])
    .unwrap();
    assert!(matches!(
        RuntimeBuildLock::new_with_resolved_extensions(
            &recipe(),
            provider(),
            closure,
            output.artifacts().to_vec(),
        )
        .unwrap_err(),
        RuntimeBuildLockCreateError::Lock(RuntimeBuildLockError::ExtensionArtifactNotLocked { .. })
    ));
}

#[test]
fn a_lock_refuses_sources_that_disagree_with_the_recipe() {
    let workspace = tempdir().unwrap();
    write_workspace(workspace.path());
    let output = read_output(workspace.path());

    let mislabeled = BuiltExtension::builtin(
        name("curl"),
        [ExtensionSource::Baseline],
        Some(PHP_VERSION.to_string()),
    )
    .unwrap();
    let closure = BuiltExtensions::new([
        mislabeled,
        record(&output, "igbinary").clone(),
        record(&output, "zlib").clone(),
    ])
    .unwrap();

    assert!(matches!(
        RuntimeBuildLock::new_with_resolved_extensions(
            &recipe(),
            provider(),
            closure,
            output.artifacts().to_vec(),
        )
        .unwrap_err(),
        RuntimeBuildLockCreateError::Lock(RuntimeBuildLockError::ExtensionSourcesMismatch {
            extension,
        }) if extension == "curl"
    ));
}

#[test]
fn a_profile_must_record_exactly_the_locked_closure() {
    let workspace = tempdir().unwrap();
    write_workspace(workspace.path());
    let output = read_output(workspace.path());
    let lock = lock_from(&output);
    let recipe = recipe();
    let profile = |extensions: BuiltExtensions| {
        RuntimeProfile::new(RuntimeProfileInput {
            runtime_fingerprint: "sha256:runtime".into(),
            build_lock_sha256: lock.sha256().unwrap().into(),
            php_version: PHP_VERSION.into(),
            sapi: RuntimeSapi::Embed,
            thread_model: ThreadModel::Nts,
            target: recipe.target().clone(),
            extensions: extensions,
            artifacts: RuntimeArtifacts::new("prefix", "worker", "php").unwrap(),
            artifact_digests: RuntimeArtifactDigests::new("a".repeat(64), "b".repeat(64)).unwrap(),
            provenance: RuntimeProvenance::new("static-php-cli")
                .unwrap()
                .with_provider_version(PROVIDER_VERSION)
                .unwrap(),
        })
        .unwrap()
    };

    lock.ensure_runtime_profile(&recipe, &profile(output.resolved_extensions().clone()))
        .unwrap();

    let other_version = BuiltExtensions::new(output.resolved_extensions().iter().map(|record| {
        if record.name() == "zlib" {
            BuiltExtension::builtin(
                record.name().clone(),
                record.sources().iter().copied(),
                Some("9.9.9".to_string()),
            )
            .unwrap()
        } else {
            record.clone()
        }
    }))
    .unwrap();
    assert!(matches!(
        lock.ensure_runtime_profile(&recipe, &profile(other_version))
            .unwrap_err(),
        RuntimeBuildLockProfileError::ExtensionsMismatch
    ));
}

#[test]
fn stale_schema_versions_are_refused_with_a_typed_error() {
    assert_eq!(RESOLVED_BUILD_LOCK_SCHEMA_VERSION, 4);
    assert_eq!(RUNTIME_PROFILE_SCHEMA_VERSION, 5);

    let workspace = tempdir().unwrap();
    write_workspace(workspace.path());
    let lock = lock_from(&read_output(workspace.path()));
    let stale_lock =
        lock.to_json()
            .unwrap()
            .replacen("\"schema_version\": 4", "\"schema_version\": 3", 1);
    assert!(matches!(
        RuntimeBuildLock::from_json(&stale_lock).unwrap_err(),
        RuntimeBuildLockJsonError::Invalid(RuntimeBuildLockError::UnsupportedSchemaVersion {
            expected: 4,
            found: 3,
        })
    ));

    let stale_profile = r#"{"schema_version":4}"#;
    assert!(matches!(
        RuntimeProfile::from_json(stale_profile).unwrap_err(),
        RuntimeProfileJsonError::Invalid(RuntimeProfileError::UnsupportedSchemaVersion {
            expected: 5,
            found: 4,
        })
    ));
}

#[test]
fn reading_one_workspace_twice_produces_identical_lock_bytes() {
    let workspace = tempdir().unwrap();
    write_workspace(workspace.path());

    let first = lock_from(&read_output(workspace.path()));
    let second = lock_from(&read_output(workspace.path()));
    assert_eq!(first.to_json().unwrap(), second.to_json().unwrap());
    assert_eq!(first.sha256().unwrap(), second.sha256().unwrap());

    write_manifest(
        workspace.path(),
        &json!([
            {"name":"ext-igbinary", "type":"php-extension", "artifact":"igbinary"},
            {"name":"ext-curl", "type":"php-extension", "artifact":null},
            {"name":"ext-zlib", "type":"php-extension", "artifact":null},
            {"name":"zlib", "type":"library", "artifact":"zlib"},
            {"name":"php", "type":"target", "artifact":"php-src"}
        ]),
        &json!(["zlib", "igbinary", "curl"]),
    );
    let reordered = lock_from(&read_output(workspace.path()));
    assert_eq!(first.to_json().unwrap(), reordered.to_json().unwrap());
}

/// The extensions PHP 8.5.12 reports from `get_loaded_extensions()` beyond a
/// provider's static closure, spelled as PHP reports them.
const CORE_EXTENSIONS: [&str; 12] = [
    "Core",
    "date",
    "hash",
    "json",
    "lexbor",
    "pcre",
    "random",
    "Reflection",
    "SPL",
    "standard",
    "uri",
    "Zend OPcache",
];

/// The 53 names a real SPC-built PHP 8.5.13 CLI reported from
/// `bin/php -n -r 'echo json_encode(get_loaded_extensions());'`.
const MEASURED_LOADED: [&str; 53] = [
    "Core",
    "date",
    "lexbor",
    "uri",
    "pcre",
    "sqlite3",
    "zlib",
    "bcmath",
    "bz2",
    "ctype",
    "curl",
    "json",
    "SPL",
    "mbstring",
    "session",
    "FFI",
    "fileinfo",
    "filter",
    "gd",
    "hash",
    "iconv",
    "standard",
    "libxml",
    "exif",
    "dom",
    "igbinary",
    "intl",
    "msgpack",
    "mysqlnd",
    "mysqli",
    "Zend OPcache",
    "pcntl",
    "PDO",
    "pdo_mysql",
    "pdo_pgsql",
    "pdo_sqlite",
    "pgsql",
    "openssl",
    "posix",
    "random",
    "readline",
    "redis",
    "Reflection",
    "SimpleXML",
    "sockets",
    "sodium",
    "tokenizer",
    "Phar",
    "xml",
    "xmlreader",
    "xmlwriter",
    "zip",
    "zstd",
];

struct PrefixFixture {
    root: TempDir,
    workspace: PathBuf,
}

impl PrefixFixture {
    /// Stages a buildroot whose `bin/php` reports `loaded` from the probe.
    fn new(loaded: &[String]) -> Self {
        let root = tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let buildroot = workspace.join("buildroot");
        for directory in [
            buildroot.join("bin"),
            buildroot.join("include/php/main"),
            buildroot.join("include/php/Zend"),
            buildroot.join("lib/pkgconfig"),
            workspace.join("source/php-src/main"),
        ] {
            fs::create_dir_all(directory).unwrap();
        }
        let names = loaded
            .iter()
            .map(|name| format!("\"{name}\""))
            .collect::<Vec<_>>()
            .join(",");
        fs::write(
            buildroot.join("bin/php"),
            format!(
                "#!/bin/sh\nprintf '%s' '{{\"php_version\":\"{PHP_VERSION}\",\"sapi\":\"cli\",\"zts\":false,\"extensions\":[{names}]}}'\n"
            ),
        )
        .unwrap();
        fs::set_permissions(buildroot.join("bin/php"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            buildroot.join("bin/php-config"),
            format!(
                "#!/bin/sh\nprefix=\"{}\"\nexec_prefix=\"${{prefix}}\"\nlibs=\"-L{}/lib -lphp -lz -lstdc++\"\nconfigure_options=\"\"\ncase \"$1\" in\n  --configure-options) echo \"$configure_options\" ;;\n  --libs) echo \"$libs\" ;;\nesac\n",
                buildroot.display(),
                buildroot.display()
            ),
        )
        .unwrap();
        fs::set_permissions(
            buildroot.join("bin/php-config"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        fs::write(
            buildroot.join("include/php/main/php_config.h"),
            "#define HAVE_JIT 1\n",
        )
        .unwrap();
        fs::write(
            buildroot.join("include/php/main/php_version.h"),
            format!("#define PHP_VERSION \"{PHP_VERSION}\"\n"),
        )
        .unwrap();
        for header in REQUIRED_PHP_HEADERS {
            fs::write(buildroot.join("include/php").join(header), b"header").unwrap();
        }
        write_archive(&buildroot.join("lib/libphp.a"), &["zend_jit.o"]);
        write_archive(&buildroot.join("lib/libz.a"), &["z.o"]);
        fs::write(
            buildroot.join("lib/pkgconfig/php.pc"),
            b"prefix=${pcfiledir}/../..\n",
        )
        .unwrap();
        fs::write(workspace.join("source/php-src/main/main.c"), b"patched").unwrap();

        Self { root, workspace }
    }

    fn materialize(
        &self,
        recipe: &RuntimeRecipe,
        lock: &RuntimeBuildLock,
    ) -> Result<ripht_build::StaticPhpCliPrefix, StaticPhpCliPrefixError> {
        materialize_static_php_cli_prefix(
            recipe,
            lock,
            &self.workspace,
            &self.root.path().join("prefix"),
            &StaticPhpCliPlatformInputs::Linux {
                compiler_sha256: DIGEST.to_string(),
            },
        )
    }
}

fn write_archive(path: &Path, members: &[&str]) {
    let mut archive = fs::File::create(path).unwrap();
    archive.write_all(b"!<arch>\n").unwrap();
    for member in members {
        let body = b"x";
        let header = format!(
            "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
            format!("{member}/"),
            "0",
            "0",
            "0",
            "100644",
            body.len()
        );
        archive.write_all(header.as_bytes()).unwrap();
        archive.write_all(body).unwrap();
        archive.write_all(b"\n").unwrap();
    }
}

/// A Linux recipe requesting `zlib`, and a lock whose closure is `zlib` plus the
/// dependency `curl`.
fn probe_inputs() -> (RuntimeRecipe, RuntimeBuildLock) {
    let recipe = RuntimeRecipe::builder(
        PHP_VERSION,
        RuntimeTargetTriple::new("x86_64-unknown-linux-musl").unwrap(),
        ExtensionInputs {
            baseline: vec!["zlib".into()],
            ..ExtensionInputs::new()
        }
        .resolve()
        .unwrap(),
    )
    .sapi(BuildSapi::Cli)
    .sapi(BuildSapi::Embed)
    .build()
    .unwrap();
    let closure = BuiltExtensions::new([
        BuiltExtension::builtin(name("curl"), [ExtensionSource::Dependency], None).unwrap(),
        BuiltExtension::builtin(name("zlib"), [ExtensionSource::Baseline], None).unwrap(),
    ])
    .unwrap();
    let lock = RuntimeBuildLock::new_with_resolved_extensions(
        &recipe,
        ProviderPin::new(
            "static-php-cli",
            PROVIDER_VERSION,
            recipe.target().clone(),
            DIGEST,
        )
        .unwrap(),
        closure,
        vec![
            ResolvedArtifact::new(
                "php-src",
                ResolvedArtifactKind::Source,
                "https://www.php.net/distributions/php-8.5.14.tar.xz",
                DIGEST,
            )
            .unwrap(),
        ],
    )
    .unwrap();

    (recipe, lock)
}

/// The names a healthy probe reports for `probe_inputs`, with `extra` added and
/// `without` removed.
fn loaded_with(extra: &[&str], without: &[&str]) -> Vec<String> {
    ["curl", "zlib"]
        .into_iter()
        .chain(CORE_EXTENSIONS)
        .chain(extra.iter().copied())
        .filter(|candidate| !without.contains(candidate))
        .map(str::to_string)
        .collect()
}

#[test]
fn probe_records_a_loaded_set_equal_to_the_closure_plus_the_core_extensions() {
    let (recipe, lock) = probe_inputs();
    let fixture = PrefixFixture::new(&loaded_with(&[], &[]));

    let prefix = fixture.materialize(&recipe, &lock).unwrap();

    assert_eq!(
        prefix
            .loaded_extensions()
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        [
            "core",
            "curl",
            "date",
            "hash",
            "json",
            "lexbor",
            "opcache",
            "pcre",
            "random",
            "reflection",
            "spl",
            "standard",
            "uri",
            "zlib",
        ]
    );
}

#[test]
fn probe_refuses_an_extension_outside_the_closure_and_the_core_set() {
    let (recipe, lock) = probe_inputs();
    let fixture = PrefixFixture::new(&loaded_with(&["xdebug"], &[]));

    assert!(matches!(
        fixture.materialize(&recipe, &lock).unwrap_err(),
        StaticPhpCliPrefixError::UnexpectedRuntimeExtension { extension } if extension == "xdebug"
    ));
}

#[test]
fn probe_refuses_a_closure_extension_the_runtime_does_not_load() {
    let (recipe, lock) = probe_inputs();
    let fixture = PrefixFixture::new(&loaded_with(&[], &["curl"]));

    assert!(matches!(
        fixture.materialize(&recipe, &lock).unwrap_err(),
        StaticPhpCliPrefixError::MissingRuntimeExtension { extension } if extension == "curl"
    ));
}

#[test]
fn probe_refuses_a_core_extension_the_runtime_does_not_load() {
    let (recipe, lock) = probe_inputs();
    let fixture = PrefixFixture::new(&loaded_with(&[], &["uri"]));

    assert!(matches!(
        fixture.materialize(&recipe, &lock).unwrap_err(),
        StaticPhpCliPrefixError::MissingRuntimeExtension { extension } if extension == "uri"
    ));
}

#[test]
fn probe_accepts_the_loaded_set_measured_on_a_real_static_prefix() {
    let core = CORE_EXTENSIONS
        .iter()
        .map(|name| {
            name.strip_prefix("Zend ")
                .unwrap_or(name)
                .to_ascii_lowercase()
        })
        .collect::<Vec<_>>();
    let closure = BuiltExtensions::new(
        MEASURED_LOADED
            .iter()
            .map(|name| {
                name.strip_prefix("Zend ")
                    .unwrap_or(name)
                    .to_ascii_lowercase()
            })
            .filter(|name| !core.contains(name))
            .map(|extension| {
                BuiltExtension::builtin(name(&extension), [ExtensionSource::Dependency], None)
                    .unwrap()
            }),
    )
    .unwrap();
    assert_eq!(closure.len(), 41);

    let recipe = RuntimeRecipe::builder(
        PHP_VERSION,
        RuntimeTargetTriple::new("x86_64-unknown-linux-musl").unwrap(),
        ExtensionInputs::new().resolve().unwrap(),
    )
    .sapi(BuildSapi::Cli)
    .sapi(BuildSapi::Embed)
    .build()
    .unwrap();
    let lock = RuntimeBuildLock::new_with_resolved_extensions(
        &recipe,
        ProviderPin::new(
            "static-php-cli",
            PROVIDER_VERSION,
            recipe.target().clone(),
            DIGEST,
        )
        .unwrap(),
        closure,
        vec![
            ResolvedArtifact::new(
                "php-src",
                ResolvedArtifactKind::Source,
                "https://www.php.net/distributions/php-8.5.14.tar.xz",
                DIGEST,
            )
            .unwrap(),
        ],
    )
    .unwrap();
    let fixture = PrefixFixture::new(&MEASURED_LOADED.map(str::to_string));

    let prefix = fixture.materialize(&recipe, &lock).unwrap();

    assert_eq!(prefix.loaded_extensions().len(), 53);
}
