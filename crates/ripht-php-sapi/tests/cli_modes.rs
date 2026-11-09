//! php-cli modes outside `ripht run`: without the exported shell callbacks
//! there is no interactive shell, and a source that exists but cannot be
//! opened is refused with its path. A libphp that archives php-cli's own
//! `php_cli.o` carries the callbacks, and readline finds them by name: macOS
//! exports them from every binary that links it, Linux only from a binary
//! linked with `--export-dynamic`, which this test binary is not.
//!
//! Its own binary: the engine starts once per process.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;

use ripht_php_sapi::{CliRequest, ExecutionError, RiphtSapi};

#[test]
fn a_binary_that_exports_no_shell_callbacks_has_no_interactive_shell() {
    RiphtSapi::start().expect("the engine starts");
    let exported = cfg!(libphp_cli_sapi) && cfg!(target_os = "macos");
    assert_eq!(RiphtSapi::has_interactive_shell(), exported);
    if !exported {
        assert!(matches!(
            RiphtSapi::execute_cli(CliRequest::new().build_interactive(None)),
            Err(ExecutionError::InteractiveShellUnavailable)
        ));
    }

    let directory = std::env::temp_dir()
        .join(format!("ripht-cli-modes-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let source = directory.join("locked.php");
    std::fs::write(&source, "<?php echo 1;").unwrap();
    std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o000))
        .unwrap();
    for command in [
        CliRequest::new().build_strip(&source),
        CliRequest::new().build_highlight(&source),
    ] {
        let refused = RiphtSapi::execute_cli(command.expect("the file exists"));
        assert!(
            matches!(&refused, Err(ExecutionError::SourceOpenFailed(path)) if *path == source),
            "{refused:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&directory);
}
