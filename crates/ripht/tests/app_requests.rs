#![cfg(all(feature = "app", feature = "run"))]

use std::fs;
use std::path::Path;

use ripht::App;
use ripht::EnvVars;
use ripht::execution::Method;

#[test]
fn app_requests_use_the_discovered_entrypoints_and_request_environment() {
    let project = tempfile::tempdir().unwrap();
    fs::write(project.path().join("composer.json"), "{}").unwrap();
    fs::create_dir(project.path().join("web")).unwrap();
    fs::create_dir(project.path().join("bin")).unwrap();
    fs::write(
        project.path().join("web/index.php"),
        r#"<?php echo implode('|', [getenv('APP_ENV'), $_SERVER['REQUEST_METHOD'],
            $_GET['name'] ?? '', basename($_SERVER['DOCUMENT_ROOT']),
            file_get_contents('php://input')]);"#,
    )
    .unwrap();
    fs::write(
        project.path().join("bin/console"),
        r#"<?php echo implode('|', [getenv('APP_ENV'), $argv[1],
            file_get_contents('php://input')]); exit(3);"#,
    )
    .unwrap();

    let env = EnvVars::builder()
        .values("application", [("APP_ENV", "local")])
        .build()
        .unwrap();
    let before = std::env::var_os("APP_ENV");
    let app = App::discover(project.path()).unwrap().env_vars(env);

    let response = app
        .request(Method::Post, "/hello?name=Rust")
        .body("payload")
        .env("APP_ENV", "production")
        .send()
        .unwrap();
    assert_eq!(response.text(), "production|POST|Rust|web|payload");

    let output = app.command(["greet"]).input("Rust\n").output().unwrap();
    assert_eq!(output.text(), "local|greet|Rust\n");
    assert_eq!(output.exit_status(), 3);

    assert_eq!(app.get("/").send().unwrap().text(), "local|GET||web|");
    assert_eq!(std::env::var_os("APP_ENV"), before);

    fs::remove_file(project.path().join("web/index.php")).unwrap();
    let error = app.get("/").send().unwrap_err();
    assert!(error.to_string().contains("web/index.php"));
}

#[cfg(unix)]
#[test]
fn app_refuses_an_entrypoint_that_moves_outside_the_project() {
    use std::os::unix::fs::symlink;

    let project = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(project.path().join("composer.json"), "{}").unwrap();
    fs::create_dir(project.path().join("public")).unwrap();
    let script = project.path().join("public/index.php");
    fs::write(&script, "<?php echo 'inside';").unwrap();
    let app = App::discover(project.path()).unwrap();
    let target = outside.path().join("index.php");
    fs::write(&target, "<?php echo 'outside';").unwrap();

    fs::remove_file(&script).unwrap();
    symlink(target, &script).unwrap();

    assert!(app.get("/").send().is_err());
}

#[test]
fn loaded_config_and_env_vars_reach_the_front_controller() {
    use ripht::EnvVars;
    use ripht::config::ConfigKey;

    let project = tempfile::tempdir().unwrap();
    fs::write(project.path().join("composer.json"), "{}").unwrap();
    fs::write(
        project.path().join("ripht.toml"),
        "[app]\npublic = 'site'\nfront_controller = 'site/front.php'\n",
    )
    .unwrap();
    fs::create_dir(project.path().join("site")).unwrap();
    fs::write(
        project.path().join("site/front.php"),
        "<?php echo basename($_SERVER['DOCUMENT_ROOT']), ':', getenv('APP_ENV');",
    )
    .unwrap();

    let env = EnvVars::builder()
        .values("default", [("APP_ENV", "local")])
        .values("deploy", [("APP_ENV", "production")])
        .build()
        .unwrap();
    assert_eq!(env.var("APP_ENV").unwrap(), "production");
    assert_eq!(env.get("APP_ENV").unwrap().source().name(), "deploy");

    let app = App::discover(project.path())
        .unwrap()
        .load_config()
        .unwrap()
        .env_vars(env);
    assert_eq!(
        app.config()
            .unwrap()
            .origin(ConfigKey::PublicRoot)
            .winner()
            .to_string(),
        "ripht.toml line 2"
    );
    assert_eq!(app.get("/").send().unwrap().text(), "site:production");
}

#[test]
fn a_second_load_config_replaces_the_first() {
    let project = tempfile::tempdir().unwrap();
    fs::write(project.path().join("composer.json"), "{}").unwrap();
    fs::create_dir(project.path().join("site")).unwrap();
    fs::create_dir(project.path().join("web")).unwrap();
    fs::write(
        project.path().join("ripht.toml"),
        "[app]\npublic = 'site'\n",
    )
    .unwrap();

    let app = App::discover(project.path())
        .unwrap()
        .load_config()
        .unwrap();
    assert_eq!(app.config().unwrap().public_root(), Path::new("site"));

    fs::write(project.path().join("ripht.toml"), "[app]\npublic = 'web'\n").unwrap();
    let app = app.load_config().unwrap();
    assert_eq!(app.config().unwrap().public_root(), Path::new("web"));
}
