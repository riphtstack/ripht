//! Shared extensions under `ripht run`: `dl()`, `extension` and `zend_extension`
//! load against the engine linked into the binary, from an `extension_dir`
//! beside it unless the ini names another.

#![cfg(any(target_os = "linux", target_os = "macos"))]

mod support;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Output, Stdio};
use std::time::Duration;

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
    support::compile_extension("ripht_dl_probe", directory.path());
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
    let mut server = KillOnDrop(
        support::isolated_command(
            env!("CARGO_BIN_EXE_ripht"),
            &root.path().join(".ripht-test-home"),
        )
        .args(["run", "-n", "-S", "127.0.0.1:0", "-t"])
        .arg(root.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("ripht run -S starts"),
    );
    let log = support::lines(server.0.stderr.take().expect("stderr is piped"));
    let banner = log
        .recv_timeout(Duration::from_secs(30))
        .expect("the server says that it started");
    let address = banner
        .rsplit_once("http://")
        .and_then(|(_, address)| address.strip_suffix(") started"))
        .unwrap_or_else(|| panic!("no address in the banner: {banner}"));
    let mut stream = TcpStream::connect(address).expect("connect to the server");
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

#[test]
fn a_setting_loads_a_shared_and_a_zend_extension() {
    let directory = tempfile::tempdir().expect("extension directory");
    let shared = support::compile_extension("ripht_dl_probe", directory.path());
    let zend = support::compile_extension("ripht_zend_probe", directory.path());
    let output = ripht_run(&[
        "-n",
        "-d",
        &format!("extension={}", shared.display()),
        "-d",
        &format!("zend_extension={}", zend.display()),
        "-r",
        r#"echo json_encode([ripht_dl_probe(), in_array("Ripht Zend Probe", get_loaded_extensions(true), true)]);"#,
    ]);

    assert_eq!(stdout(&output), "[true,true]");
    assert!(
        output.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// PHP warns before the script runs, on the streams its settings name.
#[test]
fn a_missing_extension_warns_where_php_does() {
    let home = tempfile::tempdir().expect("temporary home");
    for settings in [
        &[][..],
        &["display_startup_errors=0"],
        &["log_errors=1"],
        &["log_errors=1", "display_errors=0"],
    ] {
        let mut arguments = vec!["-n", "-d", "extension=/missing/probe.so"];
        for setting in settings {
            arguments.extend(["-d", setting]);
        }
        arguments.extend(["-r", "echo 'ran';"]);
        let stock = support::isolated_command(support::stock_php(), home.path())
            .args(&arguments)
            .output()
            .expect("php starts");
        let ripht = ripht_run(&arguments);

        assert!(stock.status.success(), "{settings:?}: {stock:?}");
        assert_eq!(
            warned_streams(&ripht),
            warned_streams(&stock),
            "{settings:?}: {ripht:?}"
        );
    }
}

/// Whether stdout and stderr name the missing extension.
fn warned_streams(output: &Output) -> [bool; 2] {
    [&output.stdout, &output.stderr].map(|stream| {
        String::from_utf8_lossy(stream)
            .contains("PHP Startup: Unable to load dynamic library '/missing/probe.so'")
    })
}
