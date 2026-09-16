use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use ripht_app::{
    App, ConfigBuilder, ConfigError, ConfigKey, ConfigOverrides, ConfigSource, EnvironmentBuilder,
    PlanError, RuntimeIdentity, SourceLocation,
};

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

    assert_eq!(defaults.public(), Path::new("public"));
    assert_eq!(defaults.front_controller(), Path::new("public/index.php"));
    assert_eq!(defaults.entry_script(), Path::new("index.php"));
    assert_eq!(
        defaults.runtime_store_path(),
        invocation
            .path()
            .canonicalize()
            .expect("invocation")
            .join(".ripht/runtime/default")
    );
    assert_eq!(defaults.address(), "127.0.0.1:8080");
    assert_eq!(defaults.workers().get(), 1);
    assert!(defaults.trace_includes().is_empty());
    assert!(defaults.trace_excludes().is_empty());
    assert_eq!(
        defaults.origin(ConfigKey::Public).winner.source,
        ConfigSource::Default
    );

    fs::write(
        root.path().join("ripht.toml"),
        "[app]\npublic = 'web'\n\n[runtime]\nstore = 'build/php'\n",
    )
    .expect("config");
    let config = ConfigBuilder::new(root.path(), invocation.path())
        .build()
        .expect("file");

    assert_eq!(config.public(), Path::new("web"));
    assert_eq!(config.entry_script(), Path::new("index.php"));
    assert_eq!(
        config.runtime_store_path(),
        root.path().canonicalize().expect("root").join("build/php")
    );
    assert_eq!(
        config.origin(ConfigKey::Public).winner.location,
        Some(SourceLocation {
            line: 2,
            column: 10
        })
    );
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
        .cli(ConfigOverrides {
            trace_include: Some(vec!["Cli\\First".to_string(), "Cli\\Second".to_string()]),
            trace_exclude: Some(vec!["Cli\\Hidden".to_string()]),
            ..ConfigOverrides::default()
        })
        .builder(ConfigOverrides {
            trace_include: Some(vec![
                "Builder\\First".to_string(),
                "Builder\\Second".to_string(),
            ]),
            trace_exclude: Some(vec!["Builder\\Hidden".to_string()]),
            ..ConfigOverrides::default()
        })
        .build()
        .expect("trace precedence");

    assert_eq!(
        config.trace_includes(),
        ["Builder\\First", "Builder\\Second"]
    );
    assert_eq!(config.trace_excludes(), ["Builder\\Hidden"]);
    for key in [ConfigKey::TraceInclude, ConfigKey::TraceExclude] {
        assert_eq!(config.origin(key).winner.source, ConfigSource::Builder);
        assert_eq!(
            config
                .origin(key)
                .overridden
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
        .builder(ConfigOverrides {
            trace_include: Some(Vec::new()),
            trace_exclude: Some(Vec::new()),
            ..ConfigOverrides::default()
        })
        .build()
        .expect("clear trace selection");

    assert!(config.trace_includes().is_empty());
    assert!(config.trace_excludes().is_empty());
    assert_eq!(
        config.origin(ConfigKey::TraceInclude).winner.source,
        ConfigSource::Builder
    );
    assert_eq!(
        config.origin(ConfigKey::TraceExclude).winner.source,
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
        .cli(ConfigOverrides {
            workers: Some(4),
            ..ConfigOverrides::default()
        })
        .builder(ConfigOverrides {
            workers: Some(5),
            ..ConfigOverrides::default()
        })
        .build()
        .expect("precedence");

    assert_eq!(config.workers().get(), 5);
    assert_eq!(
        config.origin(ConfigKey::Workers).winner.source,
        ConfigSource::Builder
    );
    assert_eq!(
        config
            .origin(ConfigKey::Workers)
            .overridden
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
fn malformed_file_rejects_before_later_overrides() {
    let root = tempfile::tempdir().expect("root");
    let path = root.path().join("ripht.toml");
    fs::write(&path, "[serve]\nworkers = 0\n").expect("config");

    let error = ConfigBuilder::new(root.path(), root.path())
        .cli(ConfigOverrides {
            workers: Some(2),
            ..ConfigOverrides::default()
        })
        .build()
        .expect_err("file must fail");
    assert!(matches!(
        error,
        ConfigError::InvalidValue {
            key: ConfigKey::Workers,
            site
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

    fs::write(&path, "[serve]\nworkers = 'secret'\n").expect("type");
    let error = ConfigBuilder::new(root.path(), root.path())
        .build()
        .expect_err("type must fail");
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
            key: ConfigKey::Workers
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
            .builder(ConfigOverrides {
                front_controller: Some(PathBuf::from("web/index.php")),
                ..ConfigOverrides::default()
            })
            .build(),
        Err(ConfigError::FrontControllerOutsidePublic { .. })
    ));

    fs::remove_file(root.path().join("ripht.toml")).expect("remove");
    let config = ConfigBuilder::new(root.path(), root.path())
        .cli(ConfigOverrides {
            public: Some(PathBuf::from("web")),
            entry_script: Some(PathBuf::from("start.php")),
            address: Some(String::from("localhost:0")),
            ..ConfigOverrides::default()
        })
        .build()
        .expect("CLI values");
    assert_eq!(config.front_controller(), Path::new("web/start.php"));
    assert_eq!(config.entry_script(), Path::new("start.php"));
    assert_eq!(config.address(), "localhost:0");

    let root_public = ConfigBuilder::new(root.path(), root.path())
        .cli(ConfigOverrides {
            public: Some(PathBuf::from(".")),
            ..ConfigOverrides::default()
        })
        .build()
        .expect("application root may be public");
    assert_eq!(root_public.public(), Path::new("."));
    assert_eq!(root_public.entry_script(), Path::new("index.php"));

    for public in ["../outside", "/absolute", ""] {
        assert!(matches!(
            ConfigBuilder::new(root.path(), root.path())
                .builder(ConfigOverrides {
                    public: Some(PathBuf::from(public)),
                    ..ConfigOverrides::default()
                })
                .build(),
            Err(ConfigError::InvalidValue {
                key: ConfigKey::Public,
                ..
            })
        ));
    }
    for address in [":8080", "localhost:65536", "localhost:invalid"] {
        assert!(matches!(
            ConfigBuilder::new(root.path(), root.path())
                .builder(ConfigOverrides {
                    address: Some(String::from(address)),
                    ..ConfigOverrides::default()
                })
                .build(),
            Err(ConfigError::InvalidValue {
                key: ConfigKey::Address,
                ..
            })
        ));
    }
}

#[test]
fn explicit_file_and_runtime_override_use_the_correct_directories() {
    let root = tempfile::tempdir().expect("root");
    let invocation = tempfile::tempdir().expect("invocation");
    fs::write(
        invocation.path().join("chosen.toml"),
        "[runtime]\nstore = 'from-file'\n",
    )
    .expect("config");

    let file = ConfigBuilder::new(root.path(), invocation.path())
        .config_file(Some(PathBuf::from("chosen.toml")))
        .build()
        .expect("explicit file");
    assert_eq!(
        file.runtime_store_path(),
        invocation
            .path()
            .canonicalize()
            .expect("invocation")
            .join("from-file")
    );

    let cli = ConfigBuilder::new(root.path(), invocation.path())
        .config_file(Some(PathBuf::from("chosen.toml")))
        .cli(ConfigOverrides {
            runtime_store: Some(PathBuf::from("from-cli")),
            ..ConfigOverrides::default()
        })
        .build()
        .expect("CLI store");
    assert_eq!(
        cli.runtime_store_path(),
        invocation
            .path()
            .canonicalize()
            .expect("invocation")
            .join("from-cli")
    );
    assert_eq!(
        cli.origin(ConfigKey::RuntimeStore).winner.source,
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
fn serialization_omits_local_roots_and_provenance() {
    let root = tempfile::tempdir().expect("root");
    let invocation = tempfile::tempdir().expect("invocation");
    let config = ConfigBuilder::new(root.path(), invocation.path())
        .environment([pair("RIPHT_SERVE_ADDRESS", "localhost:9090")])
        .builder(ConfigOverrides {
            trace_include: Some(vec!["App\\*".to_string(), "Domain\\Service::*".to_string()]),
            trace_exclude: Some(vec!["App\\Hidden::*".to_string()]),
            ..ConfigOverrides::default()
        })
        .build()
        .expect("config");
    let serialized = config.to_toml_string().expect("portable TOML");

    assert!(serialized.contains("workers = 1"));
    assert!(serialized.contains("address = \"localhost:9090\""));
    assert!(!serialized.contains(&root.path().display().to_string()));
    assert!(!serialized.contains(&invocation.path().display().to_string()));
    assert!(!format!("{config:?}").contains("localhost:9090"));
    assert!(!format!("{config:?}").contains("Domain\\Service"));

    fs::write(root.path().join("ripht.toml"), &serialized).expect("round-trip TOML");
    let reloaded = ConfigBuilder::new(root.path(), invocation.path())
        .build()
        .expect("serialized config is valid");
    assert_eq!(reloaded.address(), "localhost:9090");
    assert_eq!(reloaded.trace_includes(), ["App\\*", "Domain\\Service::*"]);
    assert_eq!(reloaded.trace_excludes(), ["App\\Hidden::*"]);

    let absolute = ConfigBuilder::new(root.path(), invocation.path())
        .builder(ConfigOverrides {
            runtime_store: Some(root.path().join("private-runtime")),
            ..ConfigOverrides::default()
        })
        .build()
        .expect("absolute store is usable");
    assert!(matches!(
        absolute.to_toml_string(),
        Err(ConfigError::NotPortable {
            key: ConfigKey::RuntimeStore
        })
    ));

    #[cfg(unix)]
    for path in ["C:/private/runtime", r"..\private-runtime"] {
        let config = ConfigBuilder::new(root.path(), invocation.path())
            .builder(ConfigOverrides {
                runtime_store: Some(PathBuf::from(path)),
                ..ConfigOverrides::default()
            })
            .build()
            .expect("Unix-relative runtime path");
        assert!(matches!(
            config.to_toml_string(),
            Err(ConfigError::NotPortable {
                key: ConfigKey::RuntimeStore
            })
        ));
    }
}

#[test]
fn project_plan_accepts_only_matching_configuration() {
    let first = tempfile::tempdir().expect("first");
    let second = tempfile::tempdir().expect("second");
    fs::write(first.path().join("composer.json"), "{}").expect("composer");

    let runtime =
        RuntimeIdentity::new("8.5", format!("sha256:{}", "a".repeat(64))).expect("runtime");
    let environment = EnvironmentBuilder::new().build();
    let plan = App::discover(first.path())
        .expect("app")
        .into_plan(environment, runtime);
    let config = ConfigBuilder::new(first.path(), first.path())
        .build()
        .expect("matching config");
    let plan = plan.with_config(config).expect("attach");
    assert_eq!(plan.config().expect("config").public(), Path::new("public"));

    let other = ConfigBuilder::new(second.path(), second.path())
        .build()
        .expect("other config");
    assert!(matches!(
        plan.with_config(other),
        Err(PlanError::ConfigAlreadyAttached)
    ));

    let another = App::discover(first.path()).expect("app").into_plan(
        EnvironmentBuilder::new().build(),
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
