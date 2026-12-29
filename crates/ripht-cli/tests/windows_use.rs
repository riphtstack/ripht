//! `ripht use` on Windows names a PHP build that is not installed, and the
//! command that installs it.

#![cfg(windows)]

use std::fs;

mod support;

use support::{isolated_command, tempdir};

#[test]
fn a_missing_build_names_the_command_that_installs_it() {
    let temp = tempdir().unwrap();
    let root = dunce::canonicalize(temp.path()).unwrap();
    let store = root.join("store");
    let advice = "On Windows, `ripht use` installs PHP from Ripht's release: name a PHP version such as 8.5.";
    fs::write(root.join("ripht.toml"), "[php]\nbuild = \"8.4\"\n").unwrap();
    fs::write(root.join("cedar.toml"), "[php]\nbuild = \"cedar\"\n").unwrap();

    for (arguments, chosen, next) in [
        (
            &["use"][..],
            format!("'8.4' from '{}'", root.join("ripht.toml").display()),
            format!(
                "\n  next: ripht use 8.4 --build-store '{}'\n",
                store.display()
            ),
        ),
        (
            &["--config", "cedar.toml", "use"],
            format!("'cedar' from '{}'", root.join("cedar.toml").display()),
            format!(" {advice}\n"),
        ),
        (
            &["use", "cedar"],
            "'cedar'".to_owned(),
            format!(" {advice}\n"),
        ),
    ] {
        let output = isolated_command(env!("CARGO_BIN_EXE_ripht"), &root.join("home"))
            .args(arguments)
            .args(["--build-store", "store"])
            .current_dir(&root)
            .output()
            .unwrap();

        assert!(!output.status.success(), "{arguments:?}");
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            format!(
                "error: PHP build {chosen} is not installed in '{}'.{next}",
                store.display()
            )
        );
    }
}
