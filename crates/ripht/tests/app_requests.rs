#![cfg(all(feature = "app", feature = "run"))]

use std::fs;

use ripht::App;
use ripht::Environment;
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

    let env = Environment::builder()
        .values("application", [("APP_ENV", "local")])
        .build()
        .unwrap();
    let before = std::env::var_os("APP_ENV");
    let app = App::discover(project.path()).unwrap().environment(env);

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
fn explicit_config_and_environment_reach_the_front_controller() {
    use ripht::config::ConfigKey;
    use ripht::{Environment, RiphtConfig};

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

    let config = RiphtConfig::load(project.path()).unwrap();
    assert_eq!(
        config.source_of(ConfigKey::PublicRoot).to_string(),
        "ripht.toml line 2"
    );

    let env = Environment::builder()
        .values("default", [("APP_ENV", "local")])
        .values("deploy", [("APP_ENV", "production")])
        .build()
        .unwrap();
    assert_eq!(env.var("APP_ENV").unwrap(), "production");
    assert_eq!(env.source_of("APP_ENV").unwrap().to_string(), "deploy");

    let other = tempfile::tempdir().unwrap();
    let other_config = RiphtConfig::builder(other.path()).build().unwrap();
    assert!(matches!(
        App::discover(project.path()).unwrap().config(other_config),
        Err(ripht::app::PlanError::ConfigRootMismatch)
    ));

    let app = App::discover(project.path())
        .unwrap()
        .config(config)
        .unwrap()
        .environment(env);
    assert_eq!(app.get("/").send().unwrap().text(), "site:production");
}
