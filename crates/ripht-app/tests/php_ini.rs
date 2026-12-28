use std::fs;

use ripht_app::{
    Config, ConfigBuilder, ConfigError, ConfigOverrides, ConfigSource, SourceLocation,
};

fn entries(config: &Config) -> Vec<(String, String, ConfigSource)> {
    config
        .php_ini()
        .map(|(name, value, origin)| (name.to_owned(), value.to_owned(), origin.winner().source))
        .collect()
}

#[test]
fn php_ini_keeps_file_order_and_each_line() {
    let root = tempfile::tempdir().expect("root");
    fs::write(
        root.path().join("ripht.toml"),
        "[php.ini]\nmemory_limit = \"64M\"\n\"opcache.validate_timestamps\" = \"0\"\n",
    )
    .expect("config");

    let config = ConfigBuilder::new(root.path(), root.path())
        .build()
        .expect("config");

    assert_eq!(
        entries(&config),
        [
            ("memory_limit".into(), "64M".into(), ConfigSource::File),
            (
                "opcache.validate_timestamps".into(),
                "0".into(),
                ConfigSource::File
            ),
        ]
    );
    let (_, _, origin) = config.php_ini().nth(1).expect("second entry");
    assert_eq!(
        origin.winner().location,
        Some(SourceLocation {
            line: 3,
            column: 33
        })
    );
    assert!(origin.overridden().is_empty());
}

#[test]
fn php_ini_refuses_a_number_or_boolean_showing_the_quoted_form() {
    let root = tempfile::tempdir().expect("root");
    let path = root.path().join("ripht.toml");

    for (written, directive, quoted) in [
        (
            "memory_limit = 256",
            "memory_limit",
            "memory_limit = \"256\"",
        ),
        (
            "display_errors = false",
            "display_errors",
            "display_errors = \"false\"",
        ),
        (
            "\"opcache.enable\" = 1",
            "opcache.enable",
            "\"opcache.enable\" = \"1\"",
        ),
    ] {
        fs::write(&path, format!("[php.ini]\n{written}\n")).expect("config");

        let error = ConfigBuilder::new(root.path(), root.path())
            .build()
            .expect_err("a non-string INI value");

        assert!(
            matches!(&error, ConfigError::PhpIniNotString { directive: named, .. } if named == directive),
            "{error:?}"
        );
        assert_eq!(error.code(), "config_php_ini_not_string");
        assert!(ConfigError::ALL_CODES.contains(&error.code()));
        let message = error.to_string();
        assert!(message.contains(directive), "{message}");
        assert!(message.contains(quoted), "{message}");
    }
}

#[test]
fn a_refused_php_ini_value_is_shown_only_when_it_holds_no_text() {
    let root = tempfile::tempdir().expect("root");
    let path = root.path().join("ripht.toml");
    let hidden = [
        "[php.ini]\n\"session.save_path\" = [\"tcp://user:48291@redis\"]",
        "[php.ini]\nsession.save_path = [[\"tcp://user:48291@redis\"], 1]",
        "[php.ini]\nsession.save_path = [48291]",
        "[php.ini]\nx = [{ password = \"48291\" }]",
        "[php.ini]\nx = { y = [\"48291\"] }",
        "[[php.ini.x]]\npassword = \"48291\"",
        "[[php.ini.session.x]]\ny = 48291",
        "[php.ini]\nmysqli.default_pw = 48291",
        "[php.ini]\nredis.password.old = 48291",
        "[php.ini]\nredis = { password = 48291 }",
        "[php.ini.redis]\npassword = 48291.5",
        "[php.ini]\nredis.token = 4829-10-01",
        "[php]\nini = { redis = { token = 4829-10-01T10:00:00Z } }",
    ];
    for written in hidden {
        fs::write(&path, written).expect("config");

        let error = ConfigBuilder::new(root.path(), root.path())
            .build()
            .expect_err(written);
        let shown = format!("{error} {error:?}");

        assert_eq!(error.code(), "config_php_ini_not_string", "{written}");
        assert!(!shown.contains("4829"), "{shown}");
        assert!(error.to_string().contains(" = \"...\""), "{error}");
    }

    for (written, quoted) in [
        ("precision = 2.5", "precision = \"2.5\""),
        ("x.start = 2026-01-31", "x.start = \"2026-01-31\""),
    ] {
        fs::write(&path, format!("[php.ini]\n{written}\n")).expect("config");

        let error = ConfigBuilder::new(root.path(), root.path())
            .build()
            .expect_err(written);

        assert!(error.to_string().contains(quoted), "{error}");
    }
}

#[test]
fn command_line_entries_win_over_rust_and_file_entries() {
    let root = tempfile::tempdir().expect("root");
    fs::write(
        root.path().join("ripht.toml"),
        "[php.ini]\nmemory_limit = \"64M\"\nmax_input_vars = \"2000\"\n",
    )
    .expect("config");
    let mut cli = ConfigOverrides::default();
    cli.php_ini = vec![("memory_limit".into(), "128M".into())];
    let mut rust = ConfigOverrides::default();
    rust.php_ini = vec![
        ("memory_limit".into(), "96M".into()),
        ("precision".into(), "10".into()),
    ];

    let config = ConfigBuilder::new(root.path(), root.path())
        .cli(cli)
        .overrides(rust)
        .build()
        .expect("config");

    assert_eq!(
        entries(&config),
        [
            ("memory_limit".into(), "128M".into(), ConfigSource::Cli),
            ("max_input_vars".into(), "2000".into(), ConfigSource::File),
            ("precision".into(), "10".into(), ConfigSource::Builder),
        ]
    );
    let (_, _, origin) = config.php_ini().next().expect("memory_limit");
    assert_eq!(
        origin
            .overridden()
            .iter()
            .map(|site| site.source)
            .collect::<Vec<_>>(),
        [ConfigSource::File, ConfigSource::Builder]
    );

    let config = config.with_php_ini("memory_limit", "256M");
    let (_, value, origin) = config.php_ini().next().expect("memory_limit");
    assert_eq!((value, origin.winner().source), ("128M", ConfigSource::Cli));
}

#[test]
fn with_php_ini_replaces_by_directive_as_a_rust_override() {
    let root = tempfile::tempdir().expect("root");
    fs::write(
        root.path().join("ripht.toml"),
        "[php.ini]\nmax_input_vars = \"2000\"\n",
    )
    .expect("config");

    let config = ConfigBuilder::new(root.path(), root.path())
        .build()
        .expect("config")
        .with_php_ini("max_input_vars", "4000")
        .with_php_ini("max_input_vars", "5000")
        .with_php_ini("precision", "10");

    assert_eq!(
        entries(&config),
        [
            (
                "max_input_vars".into(),
                "5000".into(),
                ConfigSource::Builder
            ),
            ("precision".into(), "10".into(), ConfigSource::Builder),
        ]
    );
    let (_, _, origin) = config.php_ini().next().expect("max_input_vars");
    assert_eq!(origin.winner().to_string(), "code");
    assert_eq!(
        origin
            .overridden()
            .iter()
            .map(|site| site.source)
            .collect::<Vec<_>>(),
        [ConfigSource::File, ConfigSource::Builder]
    );
}

#[test]
fn debug_output_never_contains_php_ini_values() {
    let root = tempfile::tempdir().expect("root");
    fs::write(
        root.path().join("ripht.toml"),
        "[php.ini]\n\"session.save_path\" = \"/srv/private-sessions\"\n",
    )
    .expect("config");
    let config = ConfigBuilder::new(root.path(), root.path())
        .build()
        .expect("config");

    assert!(!format!("{config:?}").contains("/srv/private-sessions"));
}

#[test]
fn php_selection_reads_past_php_ini() {
    let root = tempfile::tempdir().expect("root");
    fs::write(
        root.path().join("ripht.toml"),
        "[php]\nbuild = \"8.5\"\n\n[php.ini]\nmemory_limit = 64\n",
    )
    .expect("config");

    let config = ConfigBuilder::new(root.path(), root.path())
        .build_php_selection()
        .expect("PHP selection ignores [php.ini]");

    assert_eq!(config.php_ini().count(), 0);
}

#[test]
fn dotted_nested_and_inline_tables_flatten_into_directive_names() {
    let root = tempfile::tempdir().expect("root");
    let path = root.path().join("ripht.toml");

    for written in [
        "[php.ini]\nopcache.enable = \"1\"\nopcache.jit.buffer_size = \"0\"\n",
        "[php.ini.opcache]\nenable = \"1\"\n\n[php.ini.opcache.jit]\nbuffer_size = \"0\"\n",
        "[php]\nini = { opcache = { enable = \"1\", jit = { buffer_size = \"0\" } } }\n",
    ] {
        fs::write(&path, written).expect("config");
        let config = ConfigBuilder::new(root.path(), root.path())
            .build()
            .unwrap_or_else(|error| panic!("{written}: {error}"));

        assert_eq!(
            entries(&config),
            [
                ("opcache.enable".into(), "1".into(), ConfigSource::File),
                (
                    "opcache.jit.buffer_size".into(),
                    "0".into(),
                    ConfigSource::File
                ),
            ],
            "{written}"
        );
    }

    fs::write(&path, "[php.ini]\nopcache.enable = \"1\"\n").expect("config");
    let config = ConfigBuilder::new(root.path(), root.path())
        .build()
        .expect("config");
    let (_, _, origin) = config.php_ini().next().expect("opcache.enable");
    assert_eq!(
        origin.winner().location,
        Some(SourceLocation {
            line: 2,
            column: 18
        })
    );
}

#[test]
fn a_nested_non_string_is_refused_with_its_dotted_name() {
    let root = tempfile::tempdir().expect("root");
    fs::write(
        root.path().join("ripht.toml"),
        "[php.ini]\nopcache.jit.buffer_size = 0\n",
    )
    .expect("config");

    let error = ConfigBuilder::new(root.path(), root.path())
        .build()
        .expect_err("a non-string INI value");

    assert!(
        matches!(&error, ConfigError::PhpIniNotString { directive, location, .. }
            if directive == "opcache.jit.buffer_size"
                && *location == Some(SourceLocation { line: 2, column: 27 })),
        "{error:?}"
    );
    assert!(
        error
            .to_string()
            .ends_with("in quotes (write opcache.jit.buffer_size = \"0\")"),
        "{error}"
    );
}
