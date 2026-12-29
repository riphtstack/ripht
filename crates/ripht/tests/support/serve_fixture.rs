use std::error::Error;
use std::fs;
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use ripht::runtime::{
    BuiltExtensions, ExtensionInputs, ProviderPin, RuntimeArtifactDigests, RuntimeArtifacts,
    RuntimeLicenseEntry, RuntimeLicenseManifest, RuntimeProfile, RuntimeProfileInput,
    RuntimeProvenance, RuntimeSapi, RuntimeTargetTriple, ThreadModel,
};
use ripht::{HostControl, RunningServer, ShutdownPhase, ShutdownRequest};
use ripht_build::{
    BuildSapi, PackageSourcePolicy, ResolvedArtifact, ResolvedArtifactKind, RuntimeBuildLock,
    RuntimeRecipe,
};
use ripht_runtime_manifest::php_static_library;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The PHP release a fixture build records: the one the worker links.
pub use ripht::execution::PHP_VERSION;

/// The PHP build's worker executable.
#[cfg(unix)]
const WORKER: &str = "worker";
/// The PHP build's PHP executable.
#[cfg(unix)]
const PHP: &str = "php";
/// The PHP build's worker executable.
#[cfg(windows)]
const WORKER: &str = "worker.exe";
/// A Windows PHP build's PHP binary is its worker.
#[cfg(windows)]
const PHP: &str = WORKER;

/// Only a hang takes this long.
pub const LIMIT: Duration = Duration::from_secs(30);

/// Runs `future` and fails with a timeout error naming `what` after `bound`.
pub async fn within<T>(
    bound: Duration,
    what: &str,
    future: impl Future<Output = T>,
) -> io::Result<T> {
    tokio::time::timeout(bound, future).await.map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!("{what} did not finish within {bound:?}"),
        )
    })
}

/// Shuts `server` down gracefully and checks that it reached `Stopped`.
///
/// A graceful shutdown that does not complete is forced, and the timeout is
/// reported after the forced cleanup.
pub async fn stop(server: RunningServer, control: HostControl) -> Result<(), Box<dyn Error>> {
    let shutdown = ShutdownRequest::graceful()
        .reason("serve test complete")
        .drain(LIMIT / 3)
        .deadline(LIMIT / 2)
        .build()?;
    let forced_shutdown = ShutdownRequest::forced(Some("serve test timeout".to_string()));
    let cleanup = tokio::time::timeout(LIMIT, server.shutdown(shutdown)).await;
    let outcome = match cleanup {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(cleanup)) => return Err(Box::new(cleanup)),
        Err(_) => {
            tokio::time::timeout(LIMIT, control.shutdown(forced_shutdown))
                .await
                .map_err(|_| {
                    io::Error::new(io::ErrorKind::TimedOut, "forced server cleanup timed out")
                })??;

            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "graceful server cleanup timed out",
            )
            .into());
        }
    };

    assert_eq!(outcome.snapshot.phase, ShutdownPhase::Stopped);

    Ok(())
}

/// Sends one `GET` for `path` to `address` and returns the raw response.
pub async fn request(address: SocketAddr, path: &str) -> io::Result<Vec<u8>> {
    let mut stream = tokio::net::TcpStream::connect(address).await?;
    let head = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");

    stream.write_all(head.as_bytes()).await?;

    let mut response = Vec::new();

    stream.read_to_end(&mut response).await?;

    Ok(response)
}

/// Returns the body of a raw HTTP/1.1 `response`, decoding chunked transfer
/// encoding when the head declares it.
pub fn response_body(response: &[u8]) -> io::Result<Vec<u8>> {
    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| malformed("the response has no end of headers"))?;
    let head = String::from_utf8_lossy(&response[..split]).to_ascii_lowercase();
    let body = &response[split + 4..];

    if head.contains("transfer-encoding: chunked") {
        return dechunk(body);
    }

    Ok(body.to_vec())
}

fn dechunk(mut rest: &[u8]) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();

    loop {
        let line_end = rest
            .windows(2)
            .position(|window| window == b"\r\n")
            .ok_or_else(|| malformed("a chunk size line is unterminated"))?;
        let line = std::str::from_utf8(&rest[..line_end])
            .map_err(|_| malformed("a chunk size line is not UTF-8"))?;
        let digits = line.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(digits, 16)
            .map_err(|_| malformed("a chunk size is not hexadecimal"))?;

        rest = &rest[line_end + 2..];

        if size == 0 {
            return Ok(body);
        }

        if rest.len() < size + 2 {
            return Err(malformed("a chunk is shorter than its declared size"));
        }

        body.extend_from_slice(&rest[..size]);

        rest = &rest[size + 2..];
    }
}

fn malformed(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.to_string())
}

pub fn write_php_build(root: &Path, worker_source: &Path) -> Result<String, Box<dyn Error>> {
    fs::create_dir_all(root.join("prefix/include/php/main"))?;
    fs::create_dir_all(root.join("prefix/include/php/Zend"))?;
    fs::create_dir_all(root.join("prefix/lib"))?;
    for header in prefix_headers() {
        let path = root.join("prefix/include/php").join(header);
        fs::create_dir_all(path.parent().expect("required header parent"))?;
        fs::write(path, b"fixture")?;
    }
    fs::write(
        root.join("prefix/include/php/main/php_version.h"),
        format!(
            "#define PHP_VERSION \"{PHP_VERSION}\"\n#define PHP_VERSION_ID {}\n",
            ripht_php_sapi::PHP_VERSION_ID
        ),
    )?;
    fs::write(
        root.join("prefix/include/php/main/php_config.h"),
        b"#define HAVE_JIT 1\n",
    )?;

    let archive = static_php_archive();
    let static_library = php_static_library(std::env::consts::OS);
    fs::write(root.join("prefix").join(static_library), &archive)?;
    let archive_digest = sha256(&archive);
    let worker = fs::read(worker_source)?;
    fs::write(root.join(WORKER), &worker)?;
    #[cfg(unix)]
    {
        fs::write(root.join(PHP), b"#!/bin/sh\nexit 0\n")?;
        make_executable(&root.join(WORKER))?;
        make_executable(&root.join(PHP))?;
    }
    let php = fs::read(root.join(PHP))?;

    let extensions = ExtensionInputs::new().resolve()?;
    let runtime_target = RuntimeTargetTriple::new(runtime_target_triple())?;
    let recipe = RuntimeRecipe::builder(PHP_VERSION, runtime_target.clone(), extensions)
        .sapi(BuildSapi::Embed)
        .package_source_policy(PackageSourcePolicy::PreferBinary)
        .build()?;
    let provider = ProviderPin::new(
        "fixture-provider",
        "1.0.0",
        RuntimeTargetTriple::new(provider_target_triple())?,
        "1".repeat(64),
    )?;
    let build_lock = RuntimeBuildLock::new(
        &recipe,
        provider.clone(),
        BuiltExtensions::default(),
        vec![ResolvedArtifact::new(
            "php",
            ResolvedArtifactKind::Source,
            "https://example.com/php.tar.gz",
            "2".repeat(64),
        )?],
    )?;
    let build_lock_sha256 = build_lock.sha256()?;
    let directives = link_directives();
    let link_plan_path = root.join("prefix/lib/ripht-link-plan.json");
    fs::write(
        &link_plan_path,
        serde_json::to_vec(&serde_json::json!({
            "schema_version": ripht::advanced::build::LINK_PLAN_SCHEMA_VERSION,
            "target": {
                "os": runtime_target.os().expect("runtime operating system"),
                "arch": runtime_target.arch(),
                "env": runtime_target.environment().unwrap_or_default()
            },
            "archives": [{
                "path": static_library,
                "sha256": archive_digest
            }],
            "directives": directives,
            "directives_sha256": directives_sha256(&directives),
            "platform_inputs": {"compiler_sha256": "", "sdk_sha256": ""},
            "source_inputs": {
                "php_version": PHP_VERSION,
                "php_tarball": format!("php-{PHP_VERSION}.tar.xz"),
                "php_tarball_hash": "fixture-upstream-digest",
                "patched_files_sha256": "3".repeat(64),
                "build_lock_sha256": build_lock_sha256,
                "staticphp_builder_sha256": provider.executable_sha256()
            }
        }))?,
    )?;
    let link_plan_digest = sha256(&fs::read(link_plan_path)?);
    let fingerprint = format!("sha256:{}", sha256(&worker));
    let metadata = RuntimeProfile::new(RuntimeProfileInput {
        runtime_fingerprint: (&fingerprint).into(),
        build_lock_sha256: (&build_lock_sha256).into(),
        php_version: PHP_VERSION.into(),
        sapi: RuntimeSapi::Embed,
        thread_model: ThreadModel::Nts,
        target: runtime_target,
        extensions: BuiltExtensions::default(),
        artifacts: RuntimeArtifacts::new("prefix", WORKER, PHP)?,
        artifact_digests: RuntimeArtifactDigests::new(sha256(&worker), sha256(&php))?,
        provenance: RuntimeProvenance::new(provider.provider())?
            .with_provider_version(provider.version())?
            .with_link_plan_digest(link_plan_digest)?,
    })?;
    let notice = b"PHP fixture license\n";
    let notice_name = "php_LICENSE.txt";
    let licenses = RuntimeLicenseManifest::new(
        &metadata,
        provider,
        vec![RuntimeLicenseEntry::new(
            "php",
            "PHP-3.01",
            notice_name,
            sha256(notice),
        )?],
    )?;

    fs::write(root.join("ripht-recipe.json"), recipe.to_json()?)?;
    fs::write(root.join("ripht-build-lock.json"), build_lock.to_json()?)?;
    fs::write(root.join("ripht-runtime.json"), metadata.to_json()?)?;
    fs::write(root.join("ripht-licenses.json"), licenses.to_json()?)?;
    fs::create_dir(root.join("notices"))?;
    fs::write(root.join("notices").join(notice_name), notice)?;

    Ok(fingerprint)
}

/// The headers a PHP build's prefix carries on this host.
fn prefix_headers() -> Vec<&'static str> {
    let mut headers = ripht::advanced::build::REQUIRED_PHP_HEADERS.to_vec();
    if cfg!(windows) {
        headers.extend(ripht_runtime_manifest::WINDOWS_REQUIRED_PHP_HEADERS);
    }
    headers
}

fn runtime_target_triple() -> &'static str {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("aarch64", "macos") => "aarch64-apple-darwin",
        ("x86_64", "macos") => "x86_64-apple-darwin",
        ("aarch64", "linux") => "aarch64-unknown-linux-musl",
        ("x86_64", "linux") => "x86_64-unknown-linux-musl",
        ("x86_64", "windows") => "x86_64-pc-windows-msvc",
        _ => panic!("unsupported test target"),
    }
}

fn provider_target_triple() -> &'static str {
    match (std::env::consts::ARCH, std::env::consts::OS, target_env()) {
        ("aarch64", "macos", _) => "aarch64-apple-darwin",
        ("x86_64", "macos", _) => "x86_64-apple-darwin",
        ("x86_64", "windows", _) => "x86_64-pc-windows-msvc",
        ("aarch64", "linux", "musl") => "aarch64-unknown-linux-musl",
        ("x86_64", "linux", "musl") => "x86_64-unknown-linux-musl",
        ("aarch64", "linux", _) => "aarch64-unknown-linux-gnu",
        ("x86_64", "linux", _) => "x86_64-unknown-linux-gnu",
        _ => panic!("unsupported test target"),
    }
}

fn target_env() -> &'static str {
    if cfg!(target_env = "musl") {
        "musl"
    } else if cfg!(target_env = "gnu") {
        "gnu"
    } else {
        ""
    }
}

fn link_directives() -> Vec<String> {
    let mut directives = vec!["rustc-link-search=native={prefix}/lib".to_string()];
    match std::env::consts::OS {
        "macos" => directives.extend([
            "rustc-link-arg=-Wl,-force_load,{prefix}/lib/libphp.a".to_string(),
            "rustc-link-lib=dylib=c++".to_string(),
            "rustc-link-lib=framework=CoreFoundation".to_string(),
            "rustc-link-lib=framework=CoreServices".to_string(),
            "rustc-link-lib=framework=SystemConfiguration".to_string(),
        ]),
        "linux" => directives.extend([
            "rustc-link-arg=-Wl,--whole-archive".to_string(),
            "rustc-link-arg={prefix}/lib/libphp.a".to_string(),
            "rustc-link-arg=-Wl,--no-whole-archive".to_string(),
            "rustc-link-arg=-lstdc++".to_string(),
            "rustc-link-lib=dylib=c".to_string(),
            "rustc-link-lib=dylib=resolv".to_string(),
        ]),
        "windows" => {
            directives.push("rustc-link-arg={prefix}/lib/php8embed.lib".to_string());
            directives.extend(
                ripht_runtime_manifest::WINDOWS_REQUIRED_LINK_DIRECTIVES.map(str::to_string),
            );
        }
        _ => directives.push("rustc-link-arg={prefix}/lib/libphp.a".to_string()),
    }
    directives
}

fn directives_sha256(directives: &[String]) -> String {
    let mut digest = Sha256::new();
    for directive in directives {
        digest.update(directive);
        digest.update(b"\n");
    }
    format!("{:x}", digest.finalize())
}

fn static_php_archive() -> Vec<u8> {
    let mut archive = b"!<arch>\n".to_vec();
    let body = b"fixture";
    let header = format!(
        "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
        "zend_jit.o/",
        0,
        0,
        0,
        "100644",
        body.len()
    );
    assert_eq!(header.len(), 60);
    archive.extend_from_slice(header.as_bytes());
    archive.extend_from_slice(body);
    if !body.len().is_multiple_of(2) {
        archive.push(b'\n');
    }
    archive
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(unix)]
fn make_executable(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mut permissions = fs::metadata(path)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions)
}
