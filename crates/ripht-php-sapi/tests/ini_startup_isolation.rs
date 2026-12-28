use std::path::PathBuf;
use std::process::Command;

use ripht_php_sapi::{
    Engine, ExecutionContext, IniDirectiveError, SapiConfig,
    ensure_valid_ini_directive,
};

#[test]
fn directive_validation_preserves_host_policy_boundary() {
    assert_eq!(ensure_valid_ini_directive("memory_limit", "256M"), Ok(()));
    assert_eq!(ensure_valid_ini_directive("xdebug.mode", "debug"), Ok(()));
    assert_eq!(
        ensure_valid_ini_directive("bad=key", "value"),
        Err(IniDirectiveError::InvalidKey("bad=key".to_owned()))
    );
    assert_eq!(
        ensure_valid_ini_directive("memory_limit", "1M\nextension=other"),
        Err(IniDirectiveError::InvalidValue("memory_limit".to_owned()))
    );
}

#[test]
fn first_startup_ignores_ambient_ini_and_restores_selectors() {
    if let Some(script) = std::env::var_os("RIPHT_INI_STARTUP_CHILD_SCRIPT") {
        let phprc = std::env::var_os("PHPRC");
        let scan_dir = std::env::var_os("PHP_INI_SCAN_DIR");
        let explicit_ini = std::env::var("RIPHT_INI_EXPLICIT_PATH")
            .expect("configured explicit ini path");

        Engine::configure(
            SapiConfig::new()
                .ini_entries(vec![])
                .ini_path(&explicit_ini),
        )
        .expect("configuration before startup");

        // SAFETY: The dedicated child runs this one test with no concurrent
        // process-environment readers or writers during PHP initialization.
        unsafe { Engine::start_with_isolated_ini() }
            .expect("isolated PHP startup");

        assert_eq!(std::env::var_os("PHPRC"), phprc);
        assert_eq!(std::env::var_os("PHP_INI_SCAN_DIR"), scan_dir);

        let result =
            Engine::execute(ExecutionContext::script(PathBuf::from(script)))
                .expect("PHP ini inspection");
        let body = result
            .try_text()
            .expect("UTF-8 PHP output");
        let ambient_dir = PathBuf::from(phprc.expect("configured PHPRC"));
        let ambient_scan_dir =
            PathBuf::from(scan_dir.expect("configured scan directory"));
        let mut lines = body.lines();

        assert_eq!(result.exit_status(), 0);
        assert_eq!(lines.next(), Some("16"));
        let loaded_ini = PathBuf::from(
            lines
                .next()
                .expect("loaded PHP ini"),
        );
        assert_eq!(
            loaded_ini
                .canonicalize()
                .expect("loaded ini path"),
            PathBuf::from(explicit_ini)
                .canonicalize()
                .expect("configured ini path")
        );
        assert!(
            !body.contains(
                ambient_dir
                    .to_string_lossy()
                    .as_ref()
            )
        );
        assert!(
            !body.contains(
                ambient_scan_dir
                    .to_string_lossy()
                    .as_ref()
            )
        );
        return;
    }

    let root = tempfile::Builder::new()
        .prefix("ripht-ini-startup-")
        .tempdir()
        .unwrap();
    let ini_dir = root.path().join("ini");
    let scan_dir = root.path().join("scan");
    let explicit_dir = root.path().join("explicit");
    let explicit_ini = explicit_dir.join("php.ini");
    let script = root
        .path()
        .join("inspect.php");

    std::fs::create_dir_all(&ini_dir).expect("PHP ini directory");
    std::fs::create_dir_all(&scan_dir).expect("PHP scan directory");
    std::fs::create_dir_all(&explicit_dir).expect("explicit PHP ini directory");
    std::fs::write(ini_dir.join("php.ini"), "precision=7\n")
        .expect("ambient PHP ini");
    std::fs::write(scan_dir.join("extra.ini"), "precision=8\n")
        .expect("ambient scan ini");
    std::fs::write(&explicit_ini, "precision=16\n").expect("explicit PHP ini");
    std::fs::write(
        &script,
        "<?php echo ini_get('precision'), \"\\n\", (php_ini_loaded_file() ?: 'none'), \"\\n\", (php_ini_scanned_files() ?: 'none');",
    )
    .expect("PHP inspection script");

    let output =
        Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "first_startup_ignores_ambient_ini_and_restores_selectors",
                "--test-threads=1",
            ])
            .env("RIPHT_INI_STARTUP_CHILD_SCRIPT", &script)
            .env("RIPHT_INI_EXPLICIT_PATH", &explicit_ini)
            .env("PHPRC", &ini_dir)
            .env("PHP_INI_SCAN_DIR", &scan_dir)
            .output()
            .expect("child test should run");

    root.close()
        .expect("remove test-owned files");

    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
