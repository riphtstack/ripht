//! Shared extensions under `ripht run`: `dl()` and `zend_extension` load
//! against the engine linked into the binary, from an `extension_dir` beside
//! it unless the ini names another.

#![cfg(any(target_os = "linux", target_os = "macos"))]

mod support;

use std::env;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

/// The static prefix the build links, selected as the build selects it.
fn build_prefix() -> PathBuf {
    let home = env::var("HOME").ok();
    let version = env::var_os(ripht_runtime_manifest::PHP_VERSION_ENV)
        .map(|value| value.to_string_lossy().into_owned());
    let explicit = env::var_os(ripht_runtime_manifest::PHP_PREFIX_ENV).map(PathBuf::from);
    let candidates = ripht_runtime_manifest::prefix_candidates(
        home.as_deref(),
        version.as_deref(),
        explicit.as_deref(),
    )
    .expect("prefix candidates");
    let target_env = if cfg!(target_env = "musl") {
        "musl"
    } else if cfg!(target_os = "linux") {
        "gnu"
    } else {
        ""
    };
    ripht_runtime_manifest::select_php_prefix(
        env::consts::OS,
        env::consts::ARCH,
        target_env,
        &candidates,
        ripht_runtime_manifest::query_libs,
    )
    .expect("the prefix the build links")
    .path()
    .to_path_buf()
}

/// Compiles the probe extension against the prefix's headers into `directory`.
fn build_probe(directory: &Path) {
    let include = build_prefix().join("include/php");
    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dl_probe/ripht_dl_probe.c");
    let mut command = Command::new(env::var_os("CC").unwrap_or_else(|| "cc".into()));
    command
        .arg("-O1")
        .arg("-fPIC")
        .arg("-DCOMPILE_DL_RIPHT_DL_PROBE=1");
    for subdirectory in ["", "main", "Zend", "TSRM", "ext"] {
        command.arg(format!("-I{}", include.join(subdirectory).display()));
    }
    if cfg!(target_os = "macos") {
        command.args(["-bundle", "-undefined", "dynamic_lookup"]);
    } else {
        command.arg("-shared");
    }
    let output = command
        .arg(&source)
        .arg("-o")
        .arg(directory.join("ripht_dl_probe.so"))
        .output()
        .expect("run the C compiler");
    assert!(
        output.status.success(),
        "probe extension build failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn ripht_run(args: &[&str]) -> Output {
    let home = tempfile::tempdir().expect("temporary home");

    support::isolated_command(env!("CARGO_BIN_EXE_ripht"), home.path())
        .arg("run")
        .args(args)
        .output()
        .expect("ripht run starts")
}

fn stdout(output: &Output) -> String {
    assert!(
        output.status.success(),
        "ripht run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).expect("UTF-8 stdout")
}

#[test]
fn a_dl_extension_reaches_the_whole_engine_api() {
    let directory = tempfile::tempdir().expect("extension directory");
    build_probe(directory.path());
    let extension_dir = format!("extension_dir={}", directory.path().display());
    let output = ripht_run(&[
        "-n",
        "-d",
        &extension_dir,
        "-r",
        r#"var_dump(dl("ripht_dl_probe.so"), ripht_dl_probe());"#,
    ]);
    assert_eq!(stdout(&output), "bool(true)\nbool(true)\n");
}

/// `lib/php/extensions` beside the directory that holds the resolved binary.
fn expected_extension_dir() -> PathBuf {
    std::fs::canonicalize(env!("CARGO_BIN_EXE_ripht"))
        .expect("the binary resolves")
        .parent()
        .and_then(Path::parent)
        .expect("the binary has a parent directory")
        .join("lib/php/extensions")
}

#[test]
fn the_extension_dir_defaults_beside_the_binary() {
    let output = ripht_run(&["-n", "-r", r#"echo ini_get("extension_dir");"#]);
    assert_eq!(
        stdout(&output),
        expected_extension_dir().display().to_string()
    );
}

#[test]
fn a_symlinked_binary_takes_the_extension_dir_of_its_target() {
    let directory = tempfile::tempdir().expect("link directory");
    let link = directory.path().join("bin/ripht");
    std::fs::create_dir(directory.path().join("bin")).expect("bin directory");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_ripht"), &link).expect("symlink");
    let output = support::isolated_command(&link, &directory.path().join(".ripht-test-home"))
        .args(["run", "-n", "-r", r#"echo ini_get("extension_dir");"#])
        .output()
        .expect("the symlink runs");
    assert_eq!(
        stdout(&output),
        expected_extension_dir().display().to_string()
    );
}

/// Kills the server by its exact PID when the test ends, passing or not.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn the_development_server_takes_the_same_extension_dir() {
    let root = tempfile::tempdir().expect("document root");
    std::fs::write(
        root.path().join("index.php"),
        r#"<?php echo ini_get("extension_dir");"#,
    )
    .expect("write index.php");
    let port = TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("free port")
        .port();
    let address = format!("127.0.0.1:{port}");
    let _server = KillOnDrop(
        support::isolated_command(
            env!("CARGO_BIN_EXE_ripht"),
            &root.path().join(".ripht-test-home"),
        )
        .args(["run", "-n", "-S", &address, "-t"])
        .arg(root.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("ripht run -S starts"),
    );

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut stream = loop {
        match TcpStream::connect(&address) {
            Ok(stream) => break stream,
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Err(error) => panic!("the server did not listen: {error}"),
        }
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .expect("read timeout");
    stream
        .write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .expect("send request");
    let mut response = String::new();
    stream.read_to_string(&mut response).expect("read response");

    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .expect("a response body");
    assert_eq!(body, expected_extension_dir().display().to_string());
}

#[test]
fn php_ini_and_d_name_another_extension_dir() {
    let directory = tempfile::tempdir().expect("ini directory");
    let ini = directory.path().join("php.ini");
    std::fs::write(&ini, "extension_dir=/from/php.ini\n").expect("write php.ini");
    let ini = ini.display().to_string();
    let read = r#"echo ini_get("extension_dir");"#;

    assert_eq!(
        stdout(&ripht_run(&["-c", &ini, "-r", read])),
        "/from/php.ini"
    );
    assert_eq!(
        stdout(&ripht_run(&[
            "-c",
            &ini,
            "-d",
            "extension_dir=/from/d",
            "-r",
            read
        ])),
        "/from/d"
    );
}

/// `RIPHT_XDEBUG` names an `xdebug.so` built for the linked PHP version.
#[test]
fn xdebug_loads_as_a_zend_extension() {
    let Some(xdebug) = support::external_file("RIPHT_XDEBUG", "xdebug") else {
        return;
    };
    let zend_extension = format!("zend_extension={}", Path::new(&xdebug).display());
    let output = ripht_run(&[
        "-n",
        "-d",
        &zend_extension,
        "-d",
        "xdebug.mode=develop",
        "-r",
        r#"echo json_encode([extension_loaded("xdebug"), function_exists("xdebug_info")]);"#,
    ]);
    assert_eq!(stdout(&output), "[true,true]");
    assert!(
        output.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
