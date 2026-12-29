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

/// An application with an entrypoint and `files`, in `app` under `root`.
fn write_application(root: &Path, files: &[&str]) {
    for file in ["public/index.php"].iter().chain(files) {
        let path = root.join("app").join(file);
        fs::create_dir_all(path.parent().expect("a file has a directory")).expect("directory");
        fs::write(path, "<?php").expect("application file");
    }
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

#[test]
fn pack_names_the_packed_files_that_usually_hold_secrets() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_application(
        temp.path(),
        &[
            ".env",
            ".env.example",
            "auth.json",
            "composer.json",
            "lang/auth.json",
            "packages/api/.env.local",
        ],
    );

    let packed = ripht(temp.path(), &["app", "pack", "app", "--output", "app.tar"]);

    assert_eq!(
        String::from_utf8_lossy(&packed.stderr),
        "Warning: 'app.tar' holds files that usually contain secrets: .env, auth.json, packages/api/.env.local. Anyone who has the archive can read them.\n"
    );
    success(packed);
    let report = success(ripht(
        temp.path(),
        &["app", "unpack", "app.tar", "--cache", "cache"],
    ));
    let root = report.lines().next().unwrap().strip_prefix("root: ");
    assert!(Path::new(root.unwrap()).join(".env").is_file());
}

#[test]
fn pack_leaves_git_out() {
    let temp = tempfile::tempdir().expect("temporary directory");
    write_application(temp.path(), &["vendor/acme/acme.php"]);
    let pack = |output| {
        success(ripht(
            temp.path(),
            &["app", "pack", "app", "--output", output],
        ))
    };

    let without = pack("without.tar");
    write_application(temp.path(), &[".git/config", "vendor/acme/.git"]);
    std::os::unix::fs::symlink("config", temp.path().join("app/.git/link")).expect("symlink");
    let with = pack("with.tar");

    assert_eq!(
        without.replace("without.tar", "with.tar"),
        with,
        "`.git` changes nothing in the archive"
    );
}

/// Runs `ripht` where it must fail, and returns what it wrote to stderr.
fn failure(root: &Path, args: &[&str]) -> String {
    let output = ripht(root, args);

    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(output.stdout, b"");
    String::from_utf8(output.stderr).expect("UTF-8 stderr")
}

#[test]
fn pack_names_the_file_it_refuses() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let root = temp.path();
    write_application(root, &[]);
    let pack = ["app", "pack", "app", "--output", "app.tar"];

    let entrypoint = ["--entrypoint", "public/start.php"];
    assert_eq!(
        failure(root, &[&pack[..], &entrypoint].concat()),
        "error: Ripht could not pack 'app': entrypoint \"public/start.php\" is not a regular file in the application tree. Name a PHP file inside the application with --entrypoint.\n"
    );

    std::os::unix::fs::symlink("index.php", root.join("app/public/link.php")).expect("symlink");
    assert_eq!(
        failure(root, &pack),
        "error: Ripht could not pack 'app': unsupported symbolic link at \"public/link.php\".\n"
    );
}

#[test]
fn unpack_says_what_is_wrong_with_the_archive() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let root = temp.path();
    write_application(root, &[]);
    success(ripht(root, &["app", "pack", "app", "--output", "app.tar"]));
    let archive = fs::read(root.join("app.tar")).expect("archive");

    for (length, cause) in [
        (archive.len() - 1024, "archive has no end-of-archive marker"),
        (
            700,
            "archive ends inside the content of \"ripht-bundle.json\"",
        ),
        (100, "cannot read archive: failed to read entire block"),
        (
            0,
            "archive does not start with the member \"ripht-bundle.json\"",
        ),
    ] {
        fs::write(root.join("cut.tar"), &archive[..length]).expect("cut archive");
        assert_eq!(
            failure(root, &["app", "unpack", "cut.tar", "--cache", "cache"]),
            format!(
                "error: Ripht could not unpack 'cut.tar': {cause}. Check that the file is a complete archive from `ripht app pack`.\n"
            ),
            "{length} bytes"
        );
    }
}

#[test]
fn unpack_says_what_is_wrong_with_the_cache() {
    let temp = tempfile::tempdir().expect("temporary directory");
    let root = temp.path().canonicalize().expect("real path");
    write_application(&root, &[]);
    success(ripht(&root, &["app", "pack", "app", "--output", "app.tar"]));
    let unpack = ["app", "unpack", "app.tar", "--cache", "cache"];

    let report = success(ripht(&root, &unpack));
    let unpacked = report.lines().next().unwrap().strip_prefix("root: ");
    let unpacked = Path::new(unpacked.unwrap());
    fs::write(unpacked.join("public/index.php"), "changed").expect("change a file");
    assert_eq!(
        failure(&root, &unpack),
        format!(
            "error: The files in '{}' are not the ones Ripht unpacked. Choose a fresh directory with --cache.\n",
            unpacked.display()
        )
    );

    fs::set_permissions(root.join("cache"), fs::Permissions::from_mode(0o777)).unwrap();
    let shared = failure(&root, &unpack);
    assert!(
        shared.starts_with(&format!(
            "error: Ripht could not unpack 'app.tar': cache root {}/cache is owned by uid ",
            root.display()
        )) && shared.ends_with(
            " and not writable by group or others. Choose a private directory you can write to with --cache.\n"
        ),
        "{shared}"
    );
}
