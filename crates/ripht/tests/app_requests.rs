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
    let script = Path::new("web").join("index.php");
    assert!(error.to_string().contains(&script.display().to_string()));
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

#[test]
fn web_fatals_change_only_unsent_200_responses() {
    let project = tempfile::tempdir().unwrap();
    fs::write(project.path().join("composer.json"), "{}").unwrap();
    fs::create_dir(project.path().join("public")).unwrap();
    fs::create_dir(project.path().join("bin")).unwrap();
    fs::write(
        project.path().join("public/index.php"),
        r#"<?php
        switch ($_GET['case'] ?? '') {
            case 'throw':
                throw new RuntimeException('fatal exception');
            case 'buffered':
                ob_start();
                echo 'buffered';
                break;
            case 'explicit_200':
                header('HTTP/1.1 200 OK');
                break;
            case 'not_found':
                http_response_code(404);
                break;
            case 'sent':
                http_response_code(201);
                echo 'sent';
                flush();
                break;
            case 'finished':
                http_response_code(201);
                echo 'finished';
                fastcgi_finish_request();
                break;
            case 'warning_then_fatal':
                trigger_error('displayed warning', E_USER_WARNING);
                break;
            case 'warning':
                trigger_error('warning only', E_USER_WARNING);
                return;
            case 'handled':
                set_error_handler(static fn () => true);
                trigger_error('handled user error', E_USER_ERROR);
                echo 'ok';
                return;
            case 'caught':
                try {
                    throw new RuntimeException('caught exception');
                } catch (RuntimeException) {
                    echo 'ok';
                }
                return;
            case 'exit':
                exit(255);
            case 'ok':
                echo 'ok';
                return;
        }
        undefined_function_here();
        "#,
    )
    .unwrap();
    fs::write(
        project.path().join("public/invalid.php"),
        "<?php $broken = ;",
    )
    .unwrap();
    fs::write(
        project.path().join("bin/console"),
        "<?php http_response_code(200); undefined_function_here();",
    )
    .unwrap();

    let app = App::discover(project.path()).unwrap();
    for (case, status, displayed, message) in [
        ("throw", 500, true, "fatal exception"),
        ("throw", 500, false, "fatal exception"),
        ("buffered", 500, true, "undefined_function_here"),
        ("explicit_200", 500, true, "undefined_function_here"),
        ("not_found", 404, true, "undefined_function_here"),
        ("not_found", 404, false, "undefined_function_here"),
        ("sent", 201, true, "undefined_function_here"),
        ("finished", 201, true, "undefined_function_here"),
        ("warning_then_fatal", 200, true, "undefined_function_here"),
    ] {
        let response = app
            .get(format!("/?case={case}"))
            .ini("display_errors", if displayed { "1" } else { "0" })
            .ini("log_errors", "1")
            .send()
            .unwrap();
        assert_eq!(response.status(), status, "{case}: {}", response.text());
        assert_eq!(response.exit_status(), 255, "{case}");
        assert_eq!(
            response.text().contains(message),
            displayed && case != "finished",
            "{case}"
        );
        if case == "finished" {
            assert_eq!(response.text(), "finished");
        }
        if case == "buffered" {
            assert!(response.text().starts_with("buffered"));
        }
        if case == "warning_then_fatal" {
            assert!(response.text().contains("displayed warning"));
        }
        assert!(
            response
                .errors()
                .any(|error| error.message.contains(message)),
            "{case}: {:?}",
            response.errors().collect::<Vec<_>>()
        );
    }

    let silent = app
        .get("/?case=throw")
        .ini("display_errors", "0")
        .ini("log_errors", "0")
        .send()
        .unwrap();
    assert_eq!(silent.status(), 500);
    assert_eq!(silent.exit_status(), 255);
    assert!(silent.text().is_empty());
    assert!(!silent.has_errors());

    for (case, exit_status) in [
        ("warning", 0),
        ("handled", 0),
        ("caught", 0),
        ("exit", 255),
        ("ok", 0),
    ] {
        let response = app.get(format!("/?case={case}")).send().unwrap();
        assert_eq!(response.status(), 200, "{case}");
        assert_eq!(response.exit_status(), exit_status, "{case}");
        assert!(!response.has_errors(), "{case}");
    }
    let cli = app.command([] as [&str; 0]).output().unwrap();
    assert_eq!(cli.status(), 200);
    assert_eq!(cli.exit_status(), 255);
    assert!(
        cli.errors()
            .any(|error| error.message.contains("undefined_function_here"))
    );
    assert_eq!(app.get("/?case=ok").send().unwrap().text(), "ok");

    fs::write(
        project.path().join("ripht.toml"),
        "[app]\nfront_controller = 'public/invalid.php'\n",
    )
    .unwrap();
    let invalid = app.load_config().unwrap().get("/").send().unwrap();
    assert_eq!(invalid.status(), 500);
    assert_eq!(invalid.exit_status(), 255);
    assert!(
        invalid
            .errors()
            .any(|error| error.message.contains("syntax error"))
    );
}
