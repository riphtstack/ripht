//! What `ripht use` on Windows says when it cannot select a PHP build.

#![cfg(windows)]

use std::fs;

mod support;

use support::{isolated_command, json_report, tempdir};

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

#[test]
fn a_relative_home_is_refused_with_and_without_a_project() {
    let temp = tempdir().unwrap();
    let root = dunce::canonicalize(temp.path()).unwrap();
    let project = root.join("project");
    fs::create_dir(&project).unwrap();
    fs::write(project.join("ripht.toml"), "[php]\nbuild = \"8.4\"\n").unwrap();

    for (directory, arguments) in [(&root, &["use", "8.5"][..]), (&project, &["use"])] {
        for (variable, message) in [
            ("RIPHT_HOME", "RIPHT_HOME must be an absolute path."),
            (
                "USERPROFILE",
                "Ripht cannot find your home directory. Set RIPHT_HOME to an absolute path.",
            ),
        ] {
            let output = isolated_command(env!("CARGO_BIN_EXE_ripht"), &root.join("home"))
                .env_remove("RIPHT_HOME")
                .env(variable, "home")
                .args(arguments)
                .args(["--build-store", "store", "--json"])
                .current_dir(directory)
                .output()
                .unwrap();

            let report = json_report(&output, "use", false);
            assert_eq!(report["error"]["code"], "php_home_unavailable", "{report}");
            assert_eq!(report["error"]["message"], message);
        }
    }
}
