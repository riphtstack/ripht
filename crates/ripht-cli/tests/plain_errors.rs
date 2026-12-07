#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::fs;

mod support;

use support::{json_report, ripht_command, tempdir};

#[test]
fn a_bad_project_file_names_the_file_and_keeps_parser_details_in_debug() {
    let temp = tempdir().unwrap();
    let file = temp.path().join("ripht.toml");
    fs::write(&file, "[php\nbuild = \"Maple Cable\"\n").unwrap();
    let output = ripht_command(temp.path())
        .env("RIPHT_STRICT_ERRORS", "1")
        .args(["--config", file.to_str().unwrap(), "builds", "--json"])
        .output()
        .unwrap();
    let report = json_report(&output, "builds", false);
    assert_eq!(report["error"]["code"], "config_toml_invalid");
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains(file.to_str().unwrap())
    );
    assert!(report["error"]["detail"].is_null());
}

#[test]
fn build_lookup_suggests_a_command_and_leaves_record_details_in_debug() {
    let temp = tempdir().unwrap();
    let output = ripht_command(temp.path())
        .env("RIPHT_STRICT_ERRORS", "1")
        .args(["use", "cedar-cable", "--json"])
        .output()
        .unwrap();
    let report = json_report(&output, "use", false);
    assert_eq!(report["error"]["code"], "build_not_found");
    assert_eq!(
        report["error"]["message"],
        "PHP build 'cedar-cable' is not installed."
    );
    assert_eq!(
        report["error"]["next"],
        serde_json::json!(["ripht", "builds"])
    );
    assert!(report["error"]["detail"].is_null());
}

#[test]
fn an_unreadable_application_names_the_os_error() {
    let temp = tempdir().unwrap();
    let output = ripht_command(temp.path())
        .env("RIPHT_STRICT_ERRORS", "1")
        .args(["ext", "check", "--app", "missing", "--json"])
        .output()
        .unwrap();
    let report = json_report(&output, "ext.check", false);
    assert_eq!(report["error"]["code"], "application_unavailable");
    assert_eq!(report["error"]["source"], "os");
    assert!(report["error"]["detail"].is_string());
    assert_eq!(report["error"]["message"], "Ripht couldn't open 'missing'.");
}
