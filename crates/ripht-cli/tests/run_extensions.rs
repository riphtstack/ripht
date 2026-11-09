//! Shared extensions under `ripht run`: `dl()` and `zend_extension` load
//! against the engine linked into the binary, from an `extension_dir` beside
//! it unless the ini names another.

#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// The static prefix the build links: `RIPHT_PHP_SAPI_PREFIX`, else the first
/// candidate holding `lib/libphp.a`, in the build's order.
fn build_prefix() -> PathBuf {
    env::var_os(ripht_runtime_manifest::PHP_PREFIX_ENV)
        .map(PathBuf::from)
        .or_else(|| {
            let home = env::var("HOME").ok();
            let version = env::var_os(ripht_runtime_manifest::PHP_VERSION_ENV)
                .map(|value| value.to_string_lossy().into_owned());
            ripht_runtime_manifest::prefix_candidates(home.as_deref(), version.as_deref(), None)
                .ok()?
                .paths()
                .iter()
                .find(|prefix| prefix.join("lib/libphp.a").is_file())
                .cloned()
        })
        .expect("set RIPHT_PHP_SAPI_PREFIX to the prefix the build links")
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
    Command::new(env!("CARGO_BIN_EXE_ripht"))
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

#[test]
fn the_extension_dir_defaults_beside_the_binary() {
    let binary = Path::new(env!("CARGO_BIN_EXE_ripht"));
    let expected = binary
        .parent()
        .and_then(Path::parent)
        .expect("the binary has a parent directory")
        .join("lib/php/extensions");
    let output = ripht_run(&["-n", "-r", r#"echo ini_get("extension_dir");"#]);
    assert_eq!(stdout(&output), expected.display().to_string());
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
    let Some(xdebug) = env::var_os("RIPHT_XDEBUG") else {
        eprintln!("xdebug_loads_as_a_zend_extension: RIPHT_XDEBUG unset, not run");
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
