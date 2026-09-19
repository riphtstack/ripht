use std::error::Error;
use std::fs;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::Path;
use std::time::Duration;

use ripht::advanced::environment::EnvironmentBuilder;
use ripht::app::RuntimeIdentity;
use ripht::runtime::{
    ExtensionInputs, ProviderPin, RuntimeArtifactDigests, RuntimeArtifacts, RuntimeLicenseEntry,
    RuntimeLicenseManifest, RuntimeProfileMetadata, RuntimeProvenance, RuntimeSapi,
    RuntimeTargetTriple, ThreadModel,
};
use ripht::{App, RuntimeBundle, ShutdownPhase, ShutdownRequest, TraceSelection};
use ripht_build::{
    BuildSapi, PackageSourcePolicy, ResolvedArtifact, ResolvedArtifactKind, RuntimeBuildLock,
    RuntimeRecipe,
};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PHP_VERSION: &str = "8.5.0";

fn main() -> Result<(), Box<dyn Error>> {
    if ripht::is_worker_process() {
        ripht::run_application_worker()?;
        return Ok(());
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> Result<(), Box<dyn Error>> {
    let temp = TempDir::new()?;
    let application_root = temp.path().join("application");
    let runtime_root = temp.path().join("runtime");
    write_application(&application_root)?;
    let fingerprint = write_runtime_bundle(&runtime_root, &std::env::current_exe()?)?;

    let bundle = RuntimeBundle::load(&runtime_root)?;
    let runtime = RuntimeIdentity::new(PHP_VERSION, fingerprint)?;
    let application =
        App::discover(&application_root)?.into_plan(EnvironmentBuilder::new().build(), runtime);
    let shutdown = ShutdownRequest::graceful(
        Some("stable facade test complete".to_string()),
        Some(Duration::from_secs(1)),
        Some(Duration::from_secs(2)),
    )?;
    let forced_shutdown = ShutdownRequest::forced(Some("stable facade test timeout".to_string()));
    let server = ripht::serve(application, bundle)
        .bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
        .trace_selection(TraceSelection::new(vec!["strtoupper".to_string()], vec![]))
        .start()
        .await?;
    let address = server.local_address();
    let control = server.control();

    let operation = tokio::time::timeout(Duration::from_secs(5), async {
        let generation = control
            .set_trace_selection(TraceSelection::new(vec!["strtoupper".to_string()], vec![]))
            .await?;
        if generation < 2 {
            return Err("post-start trace generation did not advance".into());
        }

        let response = request(address).await?;
        if !response.ends_with(b"stable-serve-ok") {
            return Err(format!(
                "unexpected HTTP response: {}",
                String::from_utf8_lossy(&response)
            )
            .into());
        }

        Ok::<_, Box<dyn Error>>(())
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "stable serve operation timed out"));
    let cleanup = tokio::time::timeout(Duration::from_secs(5), server.shutdown(shutdown)).await;
    let outcome = match cleanup {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(cleanup)) => return Err(Box::new(cleanup)),
        Err(_) => {
            tokio::time::timeout(Duration::from_secs(5), control.shutdown(forced_shutdown))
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
    match operation {
        Ok(operation) => operation?,
        Err(timeout) => return Err(timeout.into()),
    }

    Ok(())
}

async fn request(address: SocketAddr) -> io::Result<Vec<u8>> {
    let mut stream = tokio::net::TcpStream::connect(address).await?;
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await?;
    Ok(response)
}

fn write_application(root: &Path) -> io::Result<()> {
    fs::create_dir_all(root.join("public"))?;
    fs::write(
        root.join("composer.json"),
        r#"{"name":"ripht/stable-serve-test"}"#,
    )?;
    fs::write(
        root.join("public/index.php"),
        "<?php echo strtolower(strtoupper('STABLE-SERVE-OK'));",
    )
}

fn write_runtime_bundle(root: &Path, worker_source: &Path) -> Result<String, Box<dyn Error>> {
    fs::create_dir_all(root.join("prefix/include/php/main"))?;
    fs::create_dir_all(root.join("prefix/include/php/Zend"))?;
    fs::create_dir_all(root.join("prefix/lib"))?;
    for header in ripht::advanced::build::REQUIRED_PHP_HEADERS {
        let path = root.join("prefix/include/php").join(header);
        fs::create_dir_all(path.parent().expect("required header parent"))?;
        fs::write(path, b"fixture")?;
    }
    fs::write(
        root.join("prefix/include/php/main/php_config.h"),
        b"#define HAVE_JIT 1\n",
    )?;

    let archive = static_php_archive();
    fs::write(root.join("prefix/lib/libphp.a"), &archive)?;
    let archive_digest = sha256(&archive);
    let worker = fs::read(worker_source)?;
    let php = b"#!/bin/sh\nexit 0\n";
    fs::write(root.join("worker"), &worker)?;
    fs::write(root.join("php"), php)?;
    make_executable(&root.join("worker"))?;
    make_executable(&root.join("php"))?;

    let extensions = ExtensionInputs::new().resolve()?;
    let runtime_target = RuntimeTargetTriple::new(runtime_target_triple())?;
    let recipe = RuntimeRecipe::builder(PHP_VERSION, runtime_target.clone(), extensions.clone())
        .sapi(BuildSapi::Embed)
        .package_source_policy(PackageSourcePolicy::PreferBinary)
        .build()?;
    let provider = ProviderPin::new(
        "stable-serve-test",
        "1.0.0",
        RuntimeTargetTriple::new(provider_target_triple())?,
        "1".repeat(64),
    )?;
    let build_lock = RuntimeBuildLock::new(
        &recipe,
        provider.clone(),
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
            "schema_version": 5,
            "target": {
                "os": runtime_target.os().expect("runtime operating system"),
                "arch": runtime_target.arch(),
                "env": runtime_target.environment().unwrap_or_default()
            },
            "archives": [{
                "path": "lib/libphp.a",
                "sha256": archive_digest
            }],
            "directives": directives,
            "directives_sha256": directives_sha256(&directives),
            "platform_inputs": {"compiler_sha256": "", "sdk_sha256": ""},
            "source_inputs": {
                "php_version": PHP_VERSION,
                "php_tarball": "php-8.5.0.tar.xz",
                "php_tarball_hash": "fixture-upstream-digest",
                "patched_files_sha256": "3".repeat(64),
                "build_lock_sha256": build_lock_sha256,
                "staticphp_builder_sha256": provider.executable_sha256(),
                "swoole_coroutine_context": "boost asm"
            }
        }))?,
    )?;
    let link_plan_digest = sha256(&fs::read(link_plan_path)?);
    let fingerprint = format!("sha256:{}", sha256(&worker));
    let metadata = RuntimeProfileMetadata::new(
        &fingerprint,
        &build_lock_sha256,
        PHP_VERSION,
        RuntimeSapi::Embed,
        ThreadModel::Nts,
        runtime_target,
        extensions,
        RuntimeArtifacts::new("prefix", "worker", "php")?,
        RuntimeArtifactDigests::new(sha256(&worker), sha256(php))?,
        RuntimeProvenance::new(provider.provider())?
            .with_provider_version(provider.version())?
            .with_link_plan_digest(link_plan_digest)?,
    )?;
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

fn runtime_target_triple() -> &'static str {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("aarch64", "macos") => "aarch64-apple-darwin",
        ("x86_64", "macos") => "x86_64-apple-darwin",
        ("aarch64", "linux") => "aarch64-unknown-linux-musl",
        ("x86_64", "linux") => "x86_64-unknown-linux-musl",
        _ => panic!("unsupported test target"),
    }
}

fn provider_target_triple() -> &'static str {
    match (std::env::consts::ARCH, std::env::consts::OS, target_env()) {
        ("aarch64", "macos", _) => "aarch64-apple-darwin",
        ("x86_64", "macos", _) => "x86_64-apple-darwin",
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
    for name in ["zend_jit.o/", "swoole_stdext.o/"] {
        let body = b"fixture";
        let header = format!(
            "{name:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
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
