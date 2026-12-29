#![cfg(any(target_os = "macos", target_os = "linux"))]

mod support;

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use support::isolated_command;

fn ripht(root: &Path) -> Command {
    let mut command = isolated_command(env!("CARGO_BIN_EXE_ripht"), &root.join("home"));
    command
        .current_dir(root)
        .env_remove("RIPHT_SPC")
        .env_remove("RIPHT_DEBUG")
        .env("PATH", root.join("bin"));
    command
}

fn spc(path: &Path, script: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn uses_the_first_configured_executable() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let bundled = root.join("home/tools/static-php-cli");
    let on_path = root.join("bin/spc");
    let configured = root.join("home/opt/spc");
    let override_path = root.join("override");
    for (path, label) in [
        (&bundled, "home tools"),
        (&on_path, "PATH"),
        (&configured, "settings"),
        (&override_path, "RIPHT_SPC"),
    ] {
        spc(
            path,
            &format!(
                "if [ \"$1\" = --version ]; then echo 'StaticPHP 3.0.0-alpha1'; else echo '{label}'; fi"
            ),
        );
    }
    let settings = root.join("home/config.toml");
    fs::write(&settings, "[spc]\npath = 'opt/spc'\n").unwrap();
    for (env, expected) in [
        (Some("override"), b"RIPHT_SPC\n".as_slice()),
        (None, b"settings\n"),
        (None, b"PATH\n"),
        (None, b"home tools\n"),
    ] {
        let mut command = ripht(root);
        if let Some(env) = env {
            command.env("RIPHT_SPC", env);
        }
        let output = command.args(["spc", "list"]).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, expected);
        assert!(output.stderr.is_empty(), "{output:?}");

        if expected == b"settings\n" {
            fs::remove_file(&settings).unwrap();
        }
        if expected == b"PATH\n" {
            fs::remove_file(&on_path).unwrap();
        }
    }
}

#[test]
fn preserves_arguments_stream_bytes_and_exit_status() {
    let root = tempfile::tempdir().unwrap();
    let tool = root.path().join("bin/spc");
    spc(
        &tool,
        r#"
if [ "$1" = --version ]; then echo 'StaticPHP 3.0.0-alpha1'; exit; fi
printf '%s\000' "$@"
printf '\377\n' >&2
exit 29
"#,
    );
    fs::write(root.path().join("ripht.toml"), "[php\nbuild").unwrap();
    let non_utf8 = OsString::from_vec(vec![b'x', 0xff]);
    let args = [
        OsStr::new("--help"),
        OsStr::new("--config"),
        OsStr::new("two words"),
        OsStr::new("--"),
        &non_utf8,
        OsStr::new(""),
    ];
    let expected = Command::new(tool).args(args).output().unwrap();
    for prefix in [
        &["spc"][..],
        &["--config", "spc", "spc"][..],
        &["--config=elsewhere.toml", "spc"][..],
    ] {
        let output = ripht(root.path()).args(prefix).args(args).output().unwrap();
        assert_eq!(output.stdout, expected.stdout, "{prefix:?}");
        assert_eq!(output.stderr, expected.stderr, "{prefix:?}");
        assert_eq!(output.status.code(), Some(29), "{prefix:?}");
    }
}

#[test]
fn reports_a_missing_or_unstartable_executable() {
    let root = tempfile::tempdir().unwrap();
    let output = ripht(root.path()).args(["spc", "--help"]).output().unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(stderr.contains("could not find spc"), "{stderr}");
    assert!(stderr.contains("Install static-php-cli 3.x"), "{stderr}");
    assert!(!root.path().join("home").exists());

    let help = ripht(root.path()).args(["help", "spc"]).output().unwrap();
    assert!(help.status.success(), "{help:?}");
    let stdout = String::from_utf8(help.stdout).unwrap();
    assert!(stdout.contains("ripht spc [ARGS]..."), "{stdout}");
    assert!(stdout.contains("export RIPHT_SPC="), "{stdout}");

    spc(
        &root.path().join("bin/spc"),
        "echo 'StaticPHP 3.0.0-alpha1'",
    );
    let output = ripht(root.path())
        .env("RIPHT_SPC", "missing")
        .args(["spc", "list"])
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr.contains("could not start spc"), "{stderr}");
    assert!(stderr.contains("missing"), "{stderr}");
}

#[test]
fn reports_the_incompatible_version() {
    let root = tempfile::tempdir().unwrap();
    for version in ["2.8.5", "3.1custom"] {
        spc(
            &root.path().join("bin/spc"),
            &format!(
                r#"if [ "$1" = --version ]; then echo 'static-php-cli {version}'; else echo 'ran SPC'; fi"#
            ),
        );
        let output = ripht(root.path()).args(["spc", "list"]).output().unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(output.stdout.is_empty());
        assert!(stderr.contains("needs static-php-cli 3.x"), "{stderr}");
        assert!(
            stderr.contains(&format!("reported '{version}'")),
            "{stderr}"
        );
    }
}

#[test]
fn receives_sigint_in_the_same_process() {
    let root = tempfile::tempdir().unwrap();
    let ready = root.path().join("ready");
    spc(
        &root.path().join("bin/spc"),
        r#"
if [ "$1" = --version ]; then echo 'StaticPHP 3.0.0-alpha1'; exit; fi
printf '%s\n' "$$" > "$1"
exec /bin/cat
"#,
    );
    let mut child = ripht(root.path())
        .arg("spc")
        .arg(&ready)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id().to_string();
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if fs::read_to_string(&ready).is_ok_and(|value| value.trim() == pid) {
            kill(Pid::from_raw(child.id() as i32), Signal::SIGINT).unwrap();
            while Instant::now() < deadline {
                if let Some(status) = child.try_wait().unwrap() {
                    assert_eq!(status.signal(), Some(Signal::SIGINT as i32));
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    child.kill().ok();
    child.wait().unwrap();
    panic!("SPC did not run as PID {pid} and exit by SIGINT");
}
