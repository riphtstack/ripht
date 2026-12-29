#![cfg(all(
    feature = "test-support",
    any(target_os = "linux", target_os = "macos")
))]

mod support;

use std::convert::Infallible;
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Stdio;
use std::thread;
use std::time::{Duration, Instant};

use ripht::advanced::build::{BuildCleanMode, BuildStore};
use ripht::build::BuildKeepReason;
use ripht::execution::PHP_VERSION;
use support::{
    install_unselected_build, isolated_command, ripht_command, tempdir,
    write_bundle_with_worker_binary,
};

#[test]
fn handoff_keeps_an_unregistered_build_leased_and_hides_the_descriptor() {
    let root = tempdir().unwrap();
    let builds = root.path().join(".ripht-test-home/builds");
    let id = install_unselected_build(&builds, |generation| {
        write_bundle_with_worker_binary(
            generation,
            Path::new(env!("CARGO_BIN_EXE_ripht")),
            PHP_VERSION,
        );
    });
    let pause = root.path().join("pause");
    fs::create_dir(&pause).unwrap();
    let code = r#"
        $holdsTheBuild = 'for fd in /dev/fd/*; do set -- "$1" "$2" $(ls -Ldi "$fd" 2>/dev/null); [ "$3" = "$2" ] && exit 9; done; exit 0';
        $exitCode = static fn (string $script): int => proc_close(proc_open(
            ['/bin/sh', '-c', $script, 'sh', $argv[1], (string) fileinode($argv[1])],
            [0 => STDIN, 1 => STDOUT, 2 => STDERR], $pipes
        ));
        echo json_encode([
            PHP_VERSION, PHP_BINARY, getenv('RIPHT_LEASE_FD'),
            $exitCode($holdsTheBuild), $exitCode('exec 7< "$1"; ' . $holdsTheBuild),
        ]);
    "#;
    let generation = builds.join("generations").join(id.as_str());
    let mut child = ripht_command(root.path())
        .args(["run", "-n", "-r", code, "--"])
        .arg(&generation)
        .env("RIPHT_PHP_BUILD", id.as_str())
        .env("RIPHT_TEST_HANDOFF_PAUSE", &pause)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let reached = pause.join("reached");
    while !fs::read_to_string(&reached).is_ok_and(|generation| generation == id.as_str()) {
        assert!(
            child.try_wait().unwrap().is_none(),
            "{:?}",
            child.wait_with_output().unwrap()
        );
        if Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!("worker didn't reach the hand-off: {output:?}");
        }
        thread::sleep(Duration::from_millis(5));
    }

    let store = BuildStore::open(&builds, |_: &Path| Ok::<(), Infallible>(())).unwrap();
    let report = store.clean(BuildCleanMode::Apply).unwrap();
    assert!(
        report
            .kept
            .iter()
            .any(|entry| entry.build_id == id && matches!(entry.reason, BuildKeepReason::Leased))
    );
    assert!(report.removed.is_empty());
    fs::write(pause.join("resume"), "").unwrap();

    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let answer: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(answer[0], PHP_VERSION);
    assert_eq!(
        answer[1],
        builds
            .canonicalize()
            .unwrap()
            .join("php")
            .join(id.as_str())
            .join("php")
            .to_str()
            .unwrap()
    );
    assert_eq!(answer[2], false);
    assert_eq!(answer[3], 0, "a PHP child holds the build's lock");
    assert_eq!(answer[4], 9, "the check misses an open directory");
}

#[test]
fn a_worker_ignores_a_lease_descriptor_for_another_directory_or_file() {
    let root = tempdir().unwrap();
    let builds = root.path().join(".ripht-test-home/builds");
    let id = install_unselected_build(&builds, |generation| {
        write_bundle_with_worker_binary(
            generation,
            Path::new(env!("CARGO_BIN_EXE_ripht")),
            PHP_VERSION,
        );
    });
    let worker = builds.join("generations").join(id.as_str()).join("worker");
    let other_file = root.path().join("unrelated");
    fs::write(&other_file, "").unwrap();

    for opened in [
        File::open(root.path()).unwrap(),
        File::open(other_file).unwrap(),
    ] {
        let source = opened.as_raw_fd();
        const INHERITED: libc::c_int = 177;
        let mut command = isolated_command(&worker, &root.path().join(".ripht-test-home"));
        command.current_dir(root.path()).env("RIPHT_LEASE_FD", INHERITED.to_string()).args([
            "run", "-n", "-r",
            "echo json_encode([PHP_VERSION, getenv('RIPHT_LEASE_FD'), file_exists('/dev/fd/177')]);",
        ]);
        // SAFETY: dup2 copies a descriptor the parent keeps open into the child.
        unsafe {
            command.pre_exec(move || {
                if libc::dup2(source, INHERITED) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let answer: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(answer, serde_json::json!([PHP_VERSION, false, false]));
    }
}

#[test]
fn php_selection_ignores_serve_settings_and_uses_the_explicit_run_config() {
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::symlink;

    let root = tempdir().unwrap();
    let home = root.path().join(".ripht-test-home");
    let builds = home.join("builds");
    let id = install_unselected_build(&builds, |generation| {
        write_bundle_with_worker_binary(
            generation,
            Path::new(env!("CARGO_BIN_EXE_ripht")),
            PHP_VERSION,
        );
    });
    let store = BuildStore::open(&builds, |_: &Path| Ok::<(), Infallible>(())).unwrap();
    store
        .name_build(&ripht::build::BuildName::parse("pinned").unwrap(), &id)
        .unwrap();

    let site = root.path().join("ripht.toml");
    fs::write(&site, "[php]\nbuild = 'pinned'\n[serve]\nunknown = true\n").unwrap();
    let alias = root.path().join("php");
    symlink(env!("CARGO_BIN_EXE_ripht"), &alias).unwrap();
    let output = isolated_command(alias, &home)
        .current_dir(root.path())
        .env("HOME", root.path())
        .env("RIPHT_SERVE_WORKERS", "abc")
        .args(["-n", "-r", "echo PHP_BINARY;"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let binary = store.root().join("php").join(id.as_str()).join("php");
    assert_eq!(output.stdout, binary.as_os_str().as_encoded_bytes());

    fs::write(&site, "[php]\nbuild = 'uninstalled'\n").unwrap();
    let explicit = root.path().join("other.toml");
    fs::write(&explicit, "[php]\nbuild = 'pinned'\n").unwrap();
    let output = ripht_command(root.path())
        .args([
            "--config",
            "other.toml",
            "run",
            "-n",
            "-r",
            "echo PHP_BINARY, ' ', bin2hex($argv[1]);",
            "--",
        ])
        .arg(std::ffi::OsString::from_vec(vec![0xff, 0x80]))
        .env("RIPHT_SERVE_WORKERS", "abc")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let expected = [binary.as_os_str().as_encoded_bytes(), b" ff80"].concat();
    assert_eq!(output.stdout, expected);

    fs::write(&explicit, "[php\n").unwrap();
    let output = ripht_command(root.path())
        .args([
            "--config",
            "other.toml",
            "run",
            "-n",
            "-r",
            "echo 'unexpected';",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("other.toml"));
}
