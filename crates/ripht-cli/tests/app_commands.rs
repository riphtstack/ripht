#![cfg(any(target_os = "macos", target_os = "linux"))]

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Output;

use support::isolated_command;

fn ripht(root: &Path, args: &[&str]) -> Output {
    let home = tempfile::tempdir().expect("temporary home");

    isolated_command(env!("CARGO_BIN_EXE_ripht"), home.path())
        .current_dir(root)
        .args(args)
        .output()
        .expect("run ripht")
}

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("UTF-8 stdout")
}

#[test]
fn pack_and_unpack_a_deterministic_bundle() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let root = temp.path();
    let app_parent = root.join("release");
    let app = app_parent.join("app");
    let script = b"<?php echo 'Application ready';";

    fs::create_dir_all(app.join("public")).expect("create public directory");
    fs::write(app.join("public/index.php"), script).expect("write entrypoint");

    success(ripht(
        root,
        &["app", "pack", "release/app", "--output", "first.tar"],
    ));
    let parent_mode = fs::metadata(&app_parent).unwrap().permissions();
    fs::set_permissions(&app_parent, fs::Permissions::from_mode(0o500)).unwrap();
    let inside = ripht(&app, &["app", "pack", ".", "--output", "second.tar"]);
    fs::set_permissions(&app_parent, parent_mode).unwrap();
    success(inside);
    assert_eq!(
        fs::read(root.join("first.tar")).unwrap(),
        fs::read(app.join("second.tar")).unwrap(),
    );

    let report = success(ripht(
        root,
        &["app", "unpack", "first.tar", "--cache", "cache"],
    ));
    let mut lines = report.lines();
    let extracted = lines.next().unwrap().strip_prefix("root: ").unwrap();
    let entrypoint = lines.next().unwrap().strip_prefix("entrypoint: ").unwrap();
    assert_eq!(entrypoint, "public/index.php");
    let extracted_script = root.join(extracted).join(entrypoint);
    assert_eq!(fs::read(&extracted_script).unwrap(), script);

    fs::write(&extracted_script, b"changed").expect("change cached entrypoint");
    let reused = ripht(root, &["app", "unpack", "first.tar", "--cache", "cache"]);
    assert!(!reused.status.success());
    assert!(String::from_utf8_lossy(&reused.stderr).contains("--cache"));
    assert_eq!(fs::read(extracted_script).unwrap(), b"changed");
}

#[test]
fn pack_keeps_existing_output_and_leaves_no_partial_archive_on_failure() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let root = temp.path();

    fs::create_dir(root.join("app")).expect("create application directory");
    fs::write(root.join("app/start.php"), "<?php echo 'Ready';").expect("write entrypoint");
    fs::write(root.join("existing.tar"), b"keep this file").expect("write existing output");

    let collision = ripht(
        root,
        &[
            "app",
            "pack",
            "app",
            "--entrypoint",
            "start.php",
            "--output",
            "existing.tar",
        ],
    );
    assert!(!collision.status.success());
    assert!(String::from_utf8_lossy(&collision.stderr).contains("existing.tar"));
    assert_eq!(
        fs::read(root.join("existing.tar")).unwrap(),
        b"keep this file"
    );

    let missing = ripht(root, &["app", "pack", "app", "--output", "missing.tar"]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("public/index.php"));
    assert!(!root.join("missing.tar").exists());
}
