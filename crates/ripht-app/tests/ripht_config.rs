use std::ffi::OsString;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ripht_app::{
    ConfigBuilder, ConfigError, ConfigKey, ConfigOverrides, ConfigSource, EnvVars, PlanError,
    Project, RuntimeIdentity, SourceLocation,
};

fn overrides(set: impl FnOnce(&mut ConfigOverrides)) -> ConfigOverrides {
    let mut overrides = ConfigOverrides::default();
    set(&mut overrides);
    overrides
}

fn pair(name: &str, value: &str) -> (OsString, OsString) {
    (OsString::from(name), OsString::from(value))
}

#[test]
fn defaults_and_file_discovery_keep_path_bases_distinct() {
    let root = tempfile::tempdir().expect("root");
    let invocation = tempfile::tempdir().expect("invocation");
    let defaults = ConfigBuilder::new(root.path(), invocation.path())
        .build()
        .expect("defaults");

    assert_eq!(defaults.public_root(), Path::new("public"));
    assert_eq!(defaults.front_controller(), Path::new("public/index.php"));
    assert_eq!(defaults.build_store(), None);
    assert_eq!(defaults.address(), SocketAddr::from(([127, 0, 0, 1], 8747)));
    assert_eq!(defaults.workers().get(), 1);
    assert!(defaults.trace_includes().is_empty());
    assert!(defaults.trace_excludes().is_empty());
    assert_eq!(
        defaults.origin(ConfigKey::PublicRoot).winner().source,
        ConfigSource::Default
    );

    fs::write(
        root.path().join("ripht.toml"),
        "[app]\npublic = 'web'\n\n[build]\nstore = 'build/php'\n",
    )
    .expect("config");
    let config = ConfigBuilder::new(root.path(), invocation.path())
        .build()
        .expect("file");

    assert_eq!(config.public_root(), Path::new("web"));
    assert_eq!(
        config.build_store(),
        Some(
            root.path()
                .canonicalize()
                .expect("root")
                .join("build/php")
                .as_path()
        )
    );
    assert_eq!(
        config.origin(ConfigKey::PublicRoot).winner().location,
        Some(SourceLocation {
            line: 2,
            column: 10
        })
    );
}

#[test]
fn an_unset_public_directory_is_the_one_with_a_front_controller() {
    let root = tempfile::tempdir().expect("root");
    let paths = |set: fn(&mut ConfigOverrides)| {
        let config = ConfigBuilder::new(root.path(), root.path())
            .overrides(overrides(set))
            .build()
            .expect("config");
        let public = config.public_root().to_path_buf();
        (public, config.front_controller().to_path_buf(), config)
    };

    for directory in ["www", "htdocs", "web"] {
        fs::create_dir(root.path().join(directory)).expect("public directory");
        fs::write(root.path().join(directory).join("index.php"), "<?php").expect("script");
        fs::write(root.path().join("ripht.toml"), "[serve]\nworkers = 4\n").expect("config");

        let (public, front_controller, config) = paths(|_| {});
        assert_eq!(public, Path::new(directory));
        assert_eq!(front_controller, Path::new(directory).join("index.php"));
        for key in [ConfigKey::PublicRoot, ConfigKey::FrontController] {
            assert_eq!(config.origin(key).winner().source, ConfigSource::Default);
        }
    }

    let (public, front_controller, _) =
        paths(|set| set.front_controller = Some(PathBuf::from("public/app.php")));
    assert_eq!(public, Path::new("public"));
    assert_eq!(front_controller, Path::new("public/app.php"));

    let (public, front_controller, _) =
        paths(|set| set.public_root = Some(PathBuf::from("public")));
    assert_eq!(public, Path::new("public"));
    assert_eq!(front_controller, Path::new("public/index.php"));
}

#[test]
fn trace_patterns_preserve_order_and_all_five_sources() {
    let root = tempfile::tempdir().expect("root");
    fs::write(
        root.path().join("ripht.toml"),
        "[serve.trace]\ninclude = ['File\\\\First', 'File\\\\Second']\nexclude = ['File\\\\Hidden']\n",
    )
    .expect("config");

    let config = ConfigBuilder::new(root.path(), root.path())
        .environment([
            pair(
                "RIPHT_SERVE_TRACE_INCLUDE",
                r#"["Environment\\First","Environment\\Second"]"#,
            ),
            pair("RIPHT_SERVE_TRACE_EXCLUDE", r#"["Environment\\Hidden"]"#),
        ])
        .cli(overrides(|set| {
            set.trace_include = Some(vec!["Cli\\First".to_string(), "Cli\\Second".to_string()]);
            set.trace_exclude = Some(vec!["Cli\\Hidden".to_string()]);
        }))
        .overrides(overrides(|set| {
            set.trace_include = Some(vec![
                "Builder\\First".to_string(),
                "Builder\\Second".to_string(),
            ]);
            set.trace_exclude = Some(vec!["Builder\\Hidden".to_string()]);
        }))
        .build()
        .expect("trace precedence");

    assert_eq!(
        config.trace_includes(),
        ["Builder\\First", "Builder\\Second"]
    );
    assert_eq!(config.trace_excludes(), ["Builder\\Hidden"]);
    for key in [ConfigKey::TraceInclude, ConfigKey::TraceExclude] {
        assert_eq!(config.origin(key).winner().source, ConfigSource::Builder);
        assert_eq!(
            config
                .origin(key)
                .overridden()
                .iter()
                .map(|site| site.source)
                .collect::<Vec<_>>(),
            [
                ConfigSource::Default,
                ConfigSource::File,
                ConfigSource::Environment,
                ConfigSource::Cli,
            ]
        );
    }
}

#[test]
fn explicit_empty_trace_lists_clear_lower_precedence_patterns() {
    let root = tempfile::tempdir().expect("root");
    fs::write(
        root.path().join("ripht.toml"),
        "[serve.trace]\ninclude = ['App\\\\*']\nexclude = ['App\\\\Hidden::*']\n",
    )
    .expect("config");

    let config = ConfigBuilder::new(root.path(), root.path())
        .overrides(overrides(|set| {
            set.trace_include = Some(Vec::new());
            set.trace_exclude = Some(Vec::new());
        }))
        .build()
        .expect("clear trace selection");

    assert!(config.trace_includes().is_empty());
    assert!(config.trace_excludes().is_empty());
    assert_eq!(
        config.origin(ConfigKey::TraceInclude).winner().source,
        ConfigSource::Builder
    );
    assert_eq!(
        config.origin(ConfigKey::TraceExclude).winner().source,
        ConfigSource::Builder
    );
}

#[test]
fn malformed_trace_patterns_fail_without_exposing_values() {
    let root = tempfile::tempdir().expect("root");
    let config_path = root.path().join("ripht.toml");
    fs::write(&config_path, "[serve.trace]\ninclude = ['valid', 7]\n").expect("config");

    let error = ConfigBuilder::new(root.path(), root.path())
        .build()
        .expect_err("mixed trace array must fail");
    assert!(matches!(
        error,
        ConfigError::InvalidValue {
            key: ConfigKey::TraceInclude,
            ..
        }
    ));

    fs::remove_file(config_path).expect("remove config");
    let error = ConfigBuilder::new(root.path(), root.path())
        .environment([pair(
            "RIPHT_SERVE_TRACE_EXCLUDE",
            r#"["private-pattern",7]"#,
        )])
        .build()
        .expect_err("mixed environment array must fail");
    assert!(matches!(
        error,
        ConfigError::InvalidValue {
            key: ConfigKey::TraceExclude,
            ..
        }
    ));
    assert!(!format!("{error:?} {error}").contains("private-pattern"));
}

#[test]
fn all_five_layers_keep_winning_and_overridden_sources() {
    let root = tempfile::tempdir().expect("root");
    let invocation = tempfile::tempdir().expect("invocation");
    fs::write(root.path().join("ripht.toml"), "[serve]\nworkers = 2\n").expect("config");

    let config = ConfigBuilder::new(root.path(), invocation.path())
        .environment([pair("RIPHT_SERVE_WORKERS", "3")])
        .cli(overrides(|set| set.workers = Some(4)))
        .overrides(overrides(|set| set.workers = Some(5)))
        .build()
        .expect("precedence");

    assert_eq!(config.workers().get(), 5);
    assert_eq!(
        config.origin(ConfigKey::Workers).winner().source,
        ConfigSource::Builder
    );
    assert_eq!(
        config
            .origin(ConfigKey::Workers)
            .overridden()
            .iter()
            .map(|site| site.source)
            .collect::<Vec<_>>(),
        [
            ConfigSource::Default,
            ConfigSource::File,
            ConfigSource::Environment,
            ConfigSource::Cli,
        ]
    );
}

#[test]
fn a_write_timeout_follows_the_serve_order() {
    let root = tempfile::tempdir().expect("root");
    let path = root.path().join("ripht.toml");
    let unset = ConfigBuilder::new(root.path(), root.path())
        .build()
        .expect("defaults");

    assert_eq!(unset.write_timeout(), None);

    fs::write(&path, "[serve]\nwrite_timeout = \"30s\"\n").expect("config");
    let file = ConfigBuilder::new(root.path(), root.path())
        .build()
        .expect("file");
    assert_eq!(file.write_timeout(), Some(Duration::from_secs(30)));
    assert_eq!(
        file.origin(ConfigKey::WriteTimeout).winner().location,
        Some(SourceLocation {
            line: 2,
            column: 17
        })
    );

    let config = ConfigBuilder::new(root.path(), root.path())
        .environment([pair("RIPHT_SERVE_WRITE_TIMEOUT", "2m")])
        .cli(overrides(|set| {
            set.write_timeout = Some(Duration::from_secs(3600))
        }))
        .overrides(overrides(|set| {
            set.write_timeout = Some(Duration::from_millis(1500))
        }))
        .build()
        .expect("precedence");
    assert_eq!(config.write_timeout(), Some(Duration::from_millis(1500)));
    assert_eq!(
        config
            .origin(ConfigKey::WriteTimeout)
            .overridden()
            .iter()
            .map(|site| site.source)
            .collect::<Vec<_>>(),
        [
            ConfigSource::Default,
            ConfigSource::File,
            ConfigSource::Environment,
            ConfigSource::Cli,
        ]
    );

    for (written, expected) in [
        ("1500ms", Duration::from_millis(1500)),
        ("2m", Duration::from_secs(120)),
        ("1h", Duration::from_secs(3600)),
    ] {
        fs::write(&path, format!("[serve]\nwrite_timeout = \"{written}\"\n")).expect("config");
        let reloaded = ConfigBuilder::new(root.path(), root.path())
            .build()
            .expect("valid write timeout");
        assert_eq!(reloaded.write_timeout(), Some(expected));
    }
}

#[test]
fn an_unusable_write_timeout_is_refused() {
    let root = tempfile::tempdir().expect("root");
    let path = root.path().join("ripht.toml");
    let refused = |error: ConfigError| {
        matches!(
            error,
            ConfigError::InvalidValue {
                key: ConfigKey::WriteTimeout,
                ..
            }
        )
    };

    for written in [
        "\"0s\"",
        "\"30\"",
        "\"30 seconds\"",
        "\"-1s\"",
        "\"1.5s\"",
        "\"18446744073709551615s\"",
        "30",
    ] {
        fs::write(&path, format!("[serve]\nwrite_timeout = {written}\n")).expect("config");
        let error = ConfigBuilder::new(root.path(), root.path())
            .build()
            .expect_err(written);
        assert!(refused(error), "{written}");
    }
    fs::remove_file(&path).expect("remove config");

    let error = ConfigBuilder::new(root.path(), root.path())
        .environment([pair("RIPHT_SERVE_WRITE_TIMEOUT", "0ms")])
        .build()
        .expect_err("zero environment timeout");
    assert!(refused(error));
    for timeout in [Duration::ZERO, Duration::from_micros(1500)] {
        let error = ConfigBuilder::new(root.path(), root.path())
            .overrides(overrides(|set| set.write_timeout = Some(timeout)))
            .build()
            .expect_err("unusable builder timeout");
        assert!(refused(error), "{timeout:?}");
    }
}

#[test]
fn malformed_file_rejects_before_later_overrides() {
    let root = tempfile::tempdir().expect("root");
    let path = root.path().join("ripht.toml");
    fs::write(&path, "[serve]\nworkers = 0\n").expect("config");

    let error = ConfigBuilder::new(root.path(), root.path())
        .cli(overrides(|set| set.workers = Some(2)))
        .build()
        .expect_err("file must fail");
    assert!(matches!(
        error,
        ConfigError::InvalidValue {
            key: ConfigKey::Workers,
            site,
            ..
        } if site.location == Some(SourceLocation { line: 2, column: 11 })
    ));

    fs::write(&path, "[serve]\nworkers = 2\nsecret = 'do-not-log'\n").expect("unknown");
    assert!(matches!(
        ConfigBuilder::new(root.path(), root.path()).build(),
        Err(ConfigError::UnknownKey {
            location: Some(SourceLocation { line: 3, column: 1 }),
            ..
        })
    ));

    fs::write(&path, "[app]\npublic = '../secret'\n").expect("private value");
    let error = ConfigBuilder::new(root.path(), root.path())
        .build()
        .expect_err("a path outside the application must fail");
    assert!(!format!("{error:?} {error}").contains("secret"));

    fs::write(&path, "[serve\nworkers = 2\n").expect("malformed TOML");
    assert!(matches!(
        ConfigBuilder::new(root.path(), root.path()).build(),
        Err(ConfigError::MalformedFile {
            location: Some(SourceLocation { line: 1, .. }),
            ..
        })
    ));

    fs::write(&path, "[credentials]\ntoken = 'do-not-log'\n").expect("unknown section");
    let error = ConfigBuilder::new(root.path(), root.path())
        .build()
        .expect_err("unknown section");
    assert!(matches!(error, ConfigError::UnknownKey { .. }));
    assert!(!format!("{error:?} {error}").contains("do-not-log"));
}

#[test]
fn an_error_names_the_setting_and_where_its_value_came_from() {
    let temp = tempfile::tempdir().expect("root");
    let root = temp.path().canonicalize().expect("canonical root");
    let file = root.join("ripht.toml");
    let named = file.display();
    let in_file = |contents: &str| {
        fs::write(&file, contents).expect("config");
        let error = ConfigBuilder::new(&root, &root)
            .build()
            .expect_err(contents);
        fs::remove_file(&file).expect("remove config");
        error.to_string()
    };
    let in_variable = |name: &str, value: &str| {
        ConfigBuilder::new(&root, &root)
            .environment([pair(name, value)])
            .build()
            .expect_err(name)
            .to_string()
    };

    let from_files = [
        (
            "[serve]\nworkers = 0\n",
            format!(
                "[serve] workers from {named} (line 2, column 11) must be a whole number, 1 or higher, not 0"
            ),
        ),
        (
            "[php]\nbuild = 'builtin'\n",
            format!(
                "[php] build from {named} (line 2, column 9) must be the name of a PHP build; \"builtin\" is reserved for the PHP built into this executable"
            ),
        ),
        (
            "[serve]\nworker = 4\n",
            format!("unknown setting [serve] worker in {named} (line 2, column 1)"),
        ),
        (
            "[serve.trace]\nonly = []\n",
            format!("unknown setting [serve.trace] only in {named} (line 2, column 1)"),
        ),
        (
            "[server]\nworkers = 4\n",
            format!("unknown setting [server] in {named} (line 1, column 2)"),
        ),
        (
            "app = 'web'\n",
            format!("[app] in {named} (line 1, column 7) must be a table of settings"),
        ),
        (
            "[serve]\ntrace = 4\n",
            format!("[serve.trace] in {named} (line 2, column 9) must be a table of settings"),
        ),
        (
            "[serve\n",
            format!("invalid TOML in {named} (line 1, column 7)"),
        ),
        (
            "[app]\npublic = 'web'\nfront_controller = 'app/index.php'\n",
            format!(
                "[app] front_controller from {named} (line 3, column 20) must be inside the public directory, [app] public from {named} (line 2, column 10)"
            ),
        ),
        (
            "[php.ini]\nopcache.enable = 1\n",
            format!(
                "[php.ini] opcache.enable in {named} (line 2, column 18) must be in quotes (write opcache.enable = \"1\")"
            ),
        ),
    ];
    for (contents, message) in from_files {
        assert_eq!(in_file(contents), message);
    }

    let from_variables = [
        (
            "RIPHT_APP_PUBLIC",
            "../web",
            "[app] public from the environment variable RIPHT_APP_PUBLIC must be a directory inside the application, such as \"public\"",
        ),
        (
            "RIPHT_APP_FRONT_CONTROLLER",
            "/index.php",
            "[app] front_controller from the environment variable RIPHT_APP_FRONT_CONTROLLER must be a PHP file inside the application, such as \"public/index.php\"",
        ),
        (
            "RIPHT_BUILD_STORE",
            "",
            "[build] store from the environment variable RIPHT_BUILD_STORE must be a directory path",
        ),
        (
            "RIPHT_SERVE_ADDRESS",
            "app.example.com:80",
            "[serve] address from the environment variable RIPHT_SERVE_ADDRESS must be an IP address or \"localhost\" with a port, such as \"127.0.0.1:8747\", not \"app.example.com:80\"",
        ),
        (
            "RIPHT_SERVE_WORKERS",
            "abc",
            "[serve] workers from the environment variable RIPHT_SERVE_WORKERS must be a whole number, 1 or higher, not \"abc\"",
        ),
        (
            "RIPHT_SERVE_WORKERS",
            "4\n2026-12-29 INFO forged: a second line of the log that is longer than any setting",
            "[serve] workers from the environment variable RIPHT_SERVE_WORKERS must be a whole number, 1 or higher, not \"4\\n2026-12-29 INFO forged: a second line of the log that is longer than any setti\"…",
        ),
        (
            "RIPHT_SERVE_WRITE_TIMEOUT",
            "30",
            "[serve] write_timeout from the environment variable RIPHT_SERVE_WRITE_TIMEOUT must be a positive whole number with ms, s, m, or h, such as \"30s\", not \"30\"",
        ),
        (
            "RIPHT_SERVE_TRACE_INCLUDE",
            "strlen",
            "[serve.trace] include from the environment variable RIPHT_SERVE_TRACE_INCLUDE must be a list of names in quotes, such as [\"strlen\"]",
        ),
        (
            "RIPHT_SERVE_TRACE_EXCLUDE",
            "[1]",
            "[serve.trace] exclude from the environment variable RIPHT_SERVE_TRACE_EXCLUDE must be a list of names in quotes, such as [\"strlen\"]",
        ),
    ];
    for (name, value, message) in from_variables {
        assert_eq!(in_variable(name, value), message);
    }

    let builder = || ConfigBuilder::new(&root, &root);
    let twice = [
        pair("RIPHT_SERVE_WORKERS", "2"),
        pair("RIPHT_SERVE_WORKERS", "3"),
    ];
    let missing = root.join("missing");
    let others = [
        (
            builder().cli(overrides(|set| set.workers = Some(0))),
            "[serve] workers from the command line must be a whole number, 1 or higher, not 0".to_string(),
        ),
        (
            builder().overrides(overrides(|set| set.workers = Some(0))),
            "[serve] workers from code must be a whole number, 1 or higher, not 0".to_string(),
        ),
        (
            builder().overrides(overrides(|set| set.front_controller = Some("app.php".into()))),
            "[app] front_controller from code must be inside the public directory, [app] public from Ripht's default".to_string(),
        ),
        (
            builder().environment(twice),
            "the environment variable RIPHT_SERVE_WORKERS is set more than once".to_string(),
        ),
        (
            ConfigBuilder::new(&missing, &root),
            format!("the application root {} can't be opened: entity not found", missing.display()),
        ),
        (
            builder().config_file(Some(missing.clone())),
            format!("{} can't be read: entity not found", missing.display()),
        ),
    ];
    for (builder, message) in others {
        assert_eq!(builder.build().expect_err(&message).to_string(), message);
    }
}

#[test]
fn a_section_reads_the_same_as_an_inline_table() {
    let root = tempfile::tempdir().expect("root");
    fs::write(
        root.path().join("ripht.toml"),
        "app = { public = 'web' }\n\
         php = { build = '8.5', ini = { precision = '5' } }\n\
         build.store = 'php'\n\
         serve = { workers = 3, trace = { include = ['strlen'] } }\n",
    )
    .expect("config");
    let config = ConfigBuilder::new(root.path(), root.path())
        .build()
        .expect("inline tables");

    assert_eq!(config.public_root(), Path::new("web"));
    assert_eq!(config.php_ini().count(), 1);
    assert!(config.build_store().expect("store").ends_with("php"));
    assert_eq!(config.workers().get(), 3);
    assert_eq!(config.trace_includes(), ["strlen"]);
    assert_eq!(
        config.origin(ConfigKey::Workers).winner().location,
        Some(SourceLocation {
            line: 4,
            column: 21
        })
    );
}

#[test]
fn misspelled_environment_settings_are_listed() {
    let root = tempfile::tempdir().expect("root");
    let config = ConfigBuilder::new(root.path(), root.path())
        .environment([
            pair("RIPHT_SERVE_WORKER", "4"),
            pair("RIPHT_SERVE_WORKERS", "4"),
            pair("RIPHT_APP_DIRECTORY", "web"),
            pair("RIPHT_PHP_BUILT", "8.5"),
            pair("RIPHT_PHP_BUILD", "8.5"),
            pair("RIPHT_PHP_VERSION", "8.5"),
            pair("RIPHT_HOME", "/srv/ripht"),
            pair("APP_ENV", "local"),
        ])
        .build()
        .expect("config");

    assert_eq!(
        config.unknown_variables(),
        [
            "RIPHT_SERVE_WORKER",
            "RIPHT_APP_DIRECTORY",
            "RIPHT_PHP_BUILT"
        ]
    );
    assert!(!format!("{config:?}").contains("web"));
}

#[test]
fn relative_application_root_is_based_on_invocation_directory() {
    let invocation = tempfile::tempdir().expect("invocation");
    let app = invocation.path().join("relative-app");
    fs::create_dir(&app).expect("app directory");
    fs::write(app.join("ripht.toml"), "[serve]\nworkers = 3\n").expect("config");

    let config = ConfigBuilder::new("relative-app", invocation.path())
        .build()
        .expect("relative app root");

    assert_eq!(
        config.app_root(),
        app.canonicalize().expect("canonical app")
    );
    assert_eq!(config.workers().get(), 3);
}

#[test]
fn duplicate_named_environment_setting_is_rejected() {
    let root = tempfile::tempdir().expect("root");
    let error = ConfigBuilder::new(root.path(), root.path())
        .environment([
            pair("RIPHT_SERVE_WORKERS", "2"),
            pair("RIPHT_SERVE_WORKERS", "3"),
        ])
        .build()
        .expect_err("duplicate setting");

    assert!(matches!(
        error,
        ConfigError::DuplicateEnvironment {
            key: ConfigKey::Workers,
            ..
        }
    ));
}

#[cfg(unix)]
#[test]
fn dangling_discovered_file_is_an_error() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().expect("root");
    symlink(
        root.path().join("missing.toml"),
        root.path().join("ripht.toml"),
    )
    .expect("dangling symlink");

    let error = ConfigBuilder::new(root.path(), root.path())
        .build()
        .expect_err("dangling config must fail");
    assert!(matches!(
        error,
        ConfigError::ReadFile { file, reason }
            if file == root.path().canonicalize().expect("canonical root").join("ripht.toml")
                && reason == std::io::ErrorKind::NotFound
    ));
}

#[test]
fn paths_scripts_and_address_are_checked_before_consumption() {
    let root = tempfile::tempdir().expect("root");
    fs::write(
        root.path().join("ripht.toml"),
        "[app]\npublic = 'web'\nfront_controller = 'public/index.php'\n",
    )
    .expect("config");
    assert!(matches!(
        ConfigBuilder::new(root.path(), root.path())
            .overrides(overrides(
                |set| set.front_controller = Some(PathBuf::from("web/index.php"))
            ))
            .build(),
        Err(ConfigError::FrontControllerOutsidePublic { .. })
    ));

    fs::remove_file(root.path().join("ripht.toml")).expect("remove");
    let config = ConfigBuilder::new(root.path(), root.path())
        .cli(overrides(|set| {
            set.public_root = Some(PathBuf::from("web"));
            set.front_controller = Some(PathBuf::from("web/start.php"));
            set.address = Some(String::from("localhost:0"));
        }))
        .build()
        .expect("CLI values");
    assert_eq!(config.front_controller(), Path::new("web/start.php"));
    assert_eq!(config.address(), SocketAddr::from(([127, 0, 0, 1], 0)));

    let root_public = ConfigBuilder::new(root.path(), root.path())
        .cli(overrides(|set| set.public_root = Some(PathBuf::from("."))))
        .build()
        .expect("application root may be public");
    assert_eq!(root_public.public_root(), Path::new("."));
    assert_eq!(root_public.front_controller(), Path::new("index.php"));

    for public in ["../outside", "/absolute", ""] {
        assert!(matches!(
            ConfigBuilder::new(root.path(), root.path())
                .overrides(overrides(
                    |set| set.public_root = Some(PathBuf::from(public))
                ))
                .build(),
            Err(ConfigError::InvalidValue {
                key: ConfigKey::PublicRoot,
                ..
            })
        ));
    }
    for address in [
        ":8080",
        "localhost",
        "localhost:65536",
        "localhost:invalid",
        "app.example.com:8080",
        "[localhost]:8080",
        "::1:8080:9090:x",
    ] {
        assert!(matches!(
            ConfigBuilder::new(root.path(), root.path())
                .overrides(overrides(|set| set.address = Some(String::from(address))))
                .build(),
            Err(ConfigError::InvalidValue {
                key: ConfigKey::Address,
                ..
            })
        ));
    }
}

#[test]
fn the_file_and_a_variable_can_each_set_one_of_the_two_paths() {
    let root = tempfile::tempdir().expect("root");
    let file = root.path().join("ripht.toml");
    let paths = |written: &str, variable: Option<(OsString, OsString)>| {
        fs::write(&file, format!("[app]\n{written}\n")).expect("config");

        ConfigBuilder::new(root.path(), root.path())
            .environment(variable)
            .build()
            .map(|config| {
                (
                    config.public_root().to_path_buf(),
                    config.front_controller().to_path_buf(),
                )
            })
    };
    let web = (PathBuf::from("web"), PathBuf::from("web/app.php"));

    assert_eq!(
        paths(
            "front_controller = 'web/app.php'",
            Some(pair("RIPHT_APP_PUBLIC", "web"))
        )
        .expect("public from the variable"),
        web
    );
    assert_eq!(
        paths(
            "public = 'web'",
            Some(pair("RIPHT_APP_FRONT_CONTROLLER", "web/app.php"))
        )
        .expect("front controller from the variable"),
        web
    );
    assert!(matches!(
        paths("front_controller = 'web/app.php'", None),
        Err(ConfigError::FrontControllerOutsidePublic { .. })
    ));
}

#[test]
fn relative_file_and_build_store_use_the_invocation_directory() {
    let root = tempfile::tempdir().expect("root");
    let invocation = tempfile::tempdir().expect("invocation");
    fs::write(
        invocation.path().join("chosen.toml"),
        "[build]\nstore = 'from-file'\n",
    )
    .expect("config");

    let file = ConfigBuilder::new(root.path(), invocation.path())
        .config_file(Some(PathBuf::from("chosen.toml")))
        .build()
        .expect("explicit file");
    assert_eq!(
        file.build_store(),
        Some(
            invocation
                .path()
                .canonicalize()
                .expect("invocation")
                .join("from-file")
                .as_path()
        )
    );

    let cli = ConfigBuilder::new(root.path(), invocation.path())
        .config_file(Some(PathBuf::from("chosen.toml")))
        .cli(overrides(|set| {
            set.build_store = Some(PathBuf::from("from-cli"))
        }))
        .build()
        .expect("CLI store");
    assert_eq!(
        cli.build_store(),
        Some(
            invocation
                .path()
                .canonicalize()
                .expect("invocation")
                .join("from-cli")
                .as_path()
        )
    );
    assert_eq!(
        cli.origin(ConfigKey::BuildStore).winner().source,
        ConfigSource::Cli
    );

    let error = ConfigBuilder::new(root.path(), invocation.path())
        .config_file(Some(PathBuf::from("missing.toml")))
        .build()
        .expect_err("explicit file is required");
    assert!(matches!(
        error,
        ConfigError::ReadFile { file, .. }
            if file == invocation.path().canonicalize().expect("invocation").join("missing.toml")
    ));
}

#[test]
fn debug_output_never_contains_setting_values() {
    let root = tempfile::tempdir().expect("root");
    let config = ConfigBuilder::new(root.path(), root.path())
        .environment([pair("RIPHT_SERVE_ADDRESS", "localhost:9090")])
        .overrides(overrides(|set| {
            set.trace_include = Some(vec!["Domain\\Service::*".to_string()]);
        }))
        .build()
        .expect("config");
    let debug = format!("{config:?}");

    assert!(!debug.contains("localhost:9090"));
    assert!(!debug.contains("Domain\\Service"));
}

#[test]
fn project_plan_accepts_only_matching_configuration() {
    let first = tempfile::tempdir().expect("first");
    let second = tempfile::tempdir().expect("second");
    fs::write(first.path().join("composer.json"), "{}").expect("composer");

    let runtime =
        RuntimeIdentity::new("8.5", format!("sha256:{}", "a".repeat(64))).expect("runtime");
    let env_vars = EnvVars::builder().build().expect("env vars");
    let plan = Project::discover(first.path())
        .expect("app")
        .into_plan(env_vars, runtime);
    let config = ConfigBuilder::new(first.path(), first.path())
        .build()
        .expect("matching config");
    let plan = plan.with_config(config).expect("attach");
    assert_eq!(
        plan.config().expect("config").public_root(),
        Path::new("public")
    );

    let other = ConfigBuilder::new(second.path(), second.path())
        .build()
        .expect("other config");
    assert!(matches!(
        plan.with_config(other),
        Err(PlanError::ConfigAlreadyAttached)
    ));

    let another = Project::discover(first.path()).expect("app").into_plan(
        EnvVars::builder().build().expect("env vars"),
        RuntimeIdentity::new("8.5", format!("sha256:{}", "a".repeat(64))).expect("runtime"),
    );
    let other = ConfigBuilder::new(second.path(), second.path())
        .build()
        .expect("other config");
    assert!(matches!(
        another.with_config(other),
        Err(PlanError::ConfigRootMismatch)
    ));
}
