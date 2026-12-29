//! `ripht` names a path as Windows shows it, without the `\\?\` that
//! [`std::fs::canonicalize`] puts in front.

#![cfg(windows)]

use std::fs;

mod support;

use support::{isolated_command, tempdir};

#[test]
fn a_problem_names_a_windows_path() {
    let temp = tempdir().unwrap();
    let root = dunce::canonicalize(temp.path()).unwrap();
    fs::create_dir_all(root.join("store/transactions")).unwrap();
    fs::write(root.join("ripht.toml"), "[php]\nbuild = \"cedar\"\n").unwrap();
    fs::write(root.join("other.toml"), "[php]\nbuild = \"cedar\"\n").unwrap();

    for (arguments, named) in [
        (&["--config", "missing.toml", "doctor"][..], "missing.toml"),
        (&["doctor"], "ripht.toml"),
        (&["--config", "other.toml", "doctor"], "other.toml"),
        (&["use", "cedar", "--build-store", "store"], "store"),
    ] {
        let output = isolated_command(env!("CARGO_BIN_EXE_ripht"), &root.join("home"))
            .args(arguments)
            .current_dir(&root)
            .output()
            .unwrap();
        let message = String::from_utf8(output.stderr).unwrap();
        let shown = root.join(named).display().to_string();

        assert!(!output.status.success(), "{arguments:?}");
        assert!(!message.contains(r"\\?\"), "{arguments:?}: {message}");
        assert!(message.contains(&shown), "{arguments:?}: {message}");
    }
}
