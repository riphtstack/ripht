use std::ffi::OsStr;
use std::fs;
use std::io;

use ripht_app::{ConfigBuilder, ConfigError, PhpSelection};

#[test]
fn environment_then_project_then_global_then_builtin() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let config_file = root.join("ripht.toml");
    fs::write(&config_file, "[php]\nbuild = '8.4'").unwrap();
    let pinned = ConfigBuilder::new(root, root).build().unwrap();
    assert!(
        pinned
            .to_toml_string()
            .unwrap()
            .contains("[php]\nbuild = \"8.4\"")
    );
    let unpinned_root = root.join("unpinned");
    fs::create_dir(&unpinned_root).unwrap();
    let unpinned = ConfigBuilder::new(&unpinned_root, root).build().unwrap();

    let lookup = |name: &str| -> Result<_, Box<dyn std::error::Error>> {
        match name {
            "8.4" => Ok("8.4.28"),
            "8.6" => Ok("8.6.0"),
            _ => Err(io::Error::new(io::ErrorKind::NotFound, "PHP build is not installed").into()),
        }
    };
    let unused_default = || panic!("an explicit or project choice does not load the default");
    let unused_lookup = |_: &str| -> Result<&str, Box<dyn std::error::Error>> {
        panic!("the default already identifies a build")
    };

    assert_eq!(
        PhpSelection::resolve(&pinned, Some(OsStr::new("8.6")), lookup, unused_default).unwrap(),
        PhpSelection::Environment("8.6.0")
    );
    assert_eq!(
        PhpSelection::resolve(
            &pinned,
            Some(OsStr::new("builtin")),
            unused_lookup,
            unused_default
        )
        .unwrap(),
        PhpSelection::Builtin { explicit: true }
    );
    assert_eq!(
        PhpSelection::resolve(&pinned, None, lookup, unused_default).unwrap(),
        PhpSelection::Project {
            file: config_file.canonicalize().unwrap(),
            build: "8.4.28",
        }
    );
    assert_eq!(
        PhpSelection::resolve(&unpinned, None, lookup, || Ok(Some("8.5.13"))).unwrap(),
        PhpSelection::GlobalDefault("8.5.13")
    );
    assert_eq!(
        PhpSelection::resolve(&unpinned, None, lookup, || Ok(None)).unwrap(),
        PhpSelection::Builtin { explicit: false }
    );
    assert!(
        PhpSelection::resolve(&pinned, Some(OsStr::new("missing")), lookup, unused_default)
            .is_err()
    );
    assert!(matches!(
        PhpSelection::resolve(&pinned, Some(OsStr::new("")), lookup, unused_default),
        Err(error) if matches!(error.downcast_ref::<ConfigError>(), Some(ConfigError::InvalidValue { .. })),
    ));

    fs::write(config_file, "[php]\nbuild = 'missing'").unwrap();
    let broken_pin = ConfigBuilder::new(root, root).build().unwrap();
    assert!(PhpSelection::resolve(&broken_pin, None, lookup, unused_default).is_err());
}

#[test]
fn the_nearest_application_config_and_explicit_file_take_precedence() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let project = workspace.join("app");
    let app = project.join("http");
    let invocation = temp.path().join("terminal");
    fs::create_dir_all(&app).unwrap();
    fs::create_dir_all(workspace.join(".cargo")).unwrap();
    fs::create_dir(&invocation).unwrap();
    fs::write(workspace.join("Cargo.toml"), "[workspace]").unwrap();
    fs::write(
        workspace.join(".cargo/config.toml"),
        "[env]\nRIPHT_PHP_BUILD = '8.6'",
    )
    .unwrap();
    fs::write(workspace.join("ripht.toml"), "[php]\nbuild = '8.5'").unwrap();
    let project_file = project.join("ripht.toml");
    fs::write(&project_file, "[php]\nbuild = '8.4'").unwrap();
    let explicit_file = invocation.join("override.toml");
    fs::write(&explicit_file, "[php]\nbuild = '8.6'").unwrap();

    for (config_file, expected_file, expected_build) in [
        (None, &project_file, "8.4"),
        (Some("override.toml"), &explicit_file, "8.6"),
    ] {
        let config = ConfigBuilder::new(&app, &invocation)
            .config_file(config_file.map(Into::into))
            .discover_ancestor_config(Some(temp.path().to_path_buf()))
            .build()
            .unwrap();
        let selection = PhpSelection::resolve(
            &config,
            None,
            |name| Ok::<_, ConfigError>(name.to_owned()),
            || panic!("the project already pins PHP"),
        )
        .unwrap();
        assert_eq!(config.app_root(), app.canonicalize().unwrap());
        assert_eq!(
            selection,
            PhpSelection::Project {
                file: expected_file.canonicalize().unwrap(),
                build: expected_build.to_owned(),
            },
        );
    }
}

#[test]
fn malformed_and_reserved_project_pins_are_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let config_file = root.join("ripht.toml");

    for pin in ["true", "''", "'builtin'"] {
        fs::write(&config_file, format!("[php]\nbuild = {pin}")).unwrap();
        let error = ConfigBuilder::new(root, root).build().unwrap_err();
        assert!(matches!(error, ConfigError::InvalidValue { .. }));
        assert!(!error.to_string().contains("builtin"));
    }
}

#[test]
fn ancestor_discovery_includes_home_and_stops_there() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let app = home.join("work/app");
    fs::create_dir_all(&app).unwrap();
    fs::write(temp.path().join("ripht.toml"), "[php]\nbuild = '8.6'").unwrap();
    let resolve = || {
        let config = ConfigBuilder::new(&app, &app)
            .discover_ancestor_config(Some(home.clone()))
            .build()
            .unwrap();
        PhpSelection::resolve(
            &config,
            None,
            |name| Ok::<_, ConfigError>(name.to_owned()),
            || Ok(None),
        )
        .unwrap()
    };

    assert_eq!(resolve(), PhpSelection::Builtin { explicit: false });

    let home_file = home.join("ripht.toml");
    fs::write(&home_file, "[php]\nbuild = '8.4'").unwrap();
    assert_eq!(
        resolve(),
        PhpSelection::Project {
            file: home_file.canonicalize().unwrap(),
            build: "8.4".to_owned(),
        }
    );
}

#[test]
fn an_application_outside_home_reads_only_its_own_config() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let shared = temp.path().join("homes/shared");
    let app = shared.join("app");
    fs::create_dir(&home).unwrap();
    fs::create_dir_all(&app).unwrap();
    fs::write(shared.join("ripht.toml"), "[php]\nbuild = '8.6'").unwrap();
    let resolve = || {
        let config = ConfigBuilder::new(&app, &app)
            .discover_ancestor_config(Some(home.clone()))
            .build()
            .unwrap();
        PhpSelection::resolve(
            &config,
            None,
            |name| Ok::<_, ConfigError>(name.to_owned()),
            || Ok(None),
        )
        .unwrap()
    };

    assert_eq!(resolve(), PhpSelection::Builtin { explicit: false });

    let app_file = app.join("ripht.toml");
    fs::write(&app_file, "[php]\nbuild = '8.5'").unwrap();
    assert_eq!(
        resolve(),
        PhpSelection::Project {
            file: app_file.canonicalize().unwrap(),
            build: "8.5".to_owned(),
        }
    );
}
