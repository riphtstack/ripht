#![cfg(unix)]

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::io::Write;
use std::os::fd::FromRawFd;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::OnceLock;

use ripht_php_sapi::{CliRequest, RiphtSapi, SapiConfig};

fn engine() -> RiphtSapi {
    static CONFIGURED: OnceLock<()> = OnceLock::new();
    CONFIGURED.get_or_init(|| {
        RiphtSapi::configure(
            SapiConfig::new()
                .sapi_name("cli")
                .pretty_name("Command Line Interface"),
        )
        .expect("CLI configuration must be valid");
    });

    RiphtSapi::try_instance().expect("PHP must initialize")
}

struct StdinReplacement {
    original: i32,
}

impl StdinReplacement {
    fn with_source(source: &[u8]) -> Self {
        // SAFETY: pipe returns two owned descriptors; File owns the write end,
        // and dup2 installs the read end only until this guard restores fd 0.
        unsafe {
            let original = libc::dup(libc::STDIN_FILENO);
            assert!(original >= 0, "test process stdin must be open");

            let mut pipe = [-1; 2];
            assert_eq!(libc::pipe(pipe.as_mut_ptr()), 0);
            let mut writer = std::fs::File::from_raw_fd(pipe[1]);
            writer
                .write_all(source)
                .expect("pipe write must succeed");
            drop(writer);

            assert_eq!(libc::dup2(pipe[0], libc::STDIN_FILENO), 0);
            assert_eq!(libc::close(pipe[0]), 0);

            Self { original }
        }
    }
}

impl Drop for StdinReplacement {
    fn drop(&mut self) {
        // SAFETY: `original` is the duplicate this guard created, and no PHP
        // request remains active when the guard drops.
        unsafe {
            assert_eq!(libc::dup2(self.original, libc::STDIN_FILENO), 0);
            assert_eq!(libc::close(self.original), 0);
        }
    }
}

fn descriptors() -> BTreeSet<i32> {
    let names = std::fs::read_dir("/dev/fd")
        .expect("descriptor table must be readable")
        .filter_map(Result::ok)
        .filter_map(|entry| {
            entry
                .file_name()
                .to_str()?
                .parse::<i32>()
                .ok()
        })
        .collect::<Vec<_>>();

    names
        .into_iter()
        // SAFETY: F_GETFD only reads descriptor flags; stale entries return -1.
        .filter(|fd| unsafe { libc::fcntl(*fd, libc::F_GETFD) } >= 0)
        .collect()
}

#[test]
fn native_cli_modes_use_real_php_sources() {
    let php = engine();

    let inline = php
        .execute_cli(
            CliRequest::new()
                .with_arg(vec![0xff, 0x80])
                .build_inline(
                    b"echo __FILE__, '|', $argv[0], '|', bin2hex($argv[1]);"
                        .to_vec(),
                ),
        )
        .expect("inline command must execute");
    assert_eq!(inline.exit_status(), 0);
    assert_eq!(inline.body(), b"Command line code|Standard input code|ff80");

    let chunks = Rc::new(RefCell::new(Vec::new()));
    let captured = Rc::clone(&chunks);
    let streaming = php
        .execute_cli_streaming(
            CliRequest::new()
                .build_inline(b"echo 'one'; flush(); echo 'two';".to_vec()),
            move |bytes| {
                captured
                    .borrow_mut()
                    .extend_from_slice(bytes)
            },
        )
        .expect("streaming command must execute");
    assert_eq!(streaming.exit_status(), 0);
    assert!(streaming.body().is_empty());
    assert_eq!(&*chunks.borrow(), b"onetwo");

    let exited = php
        .execute_cli(CliRequest::new().build_inline(b"exit(42);".to_vec()))
        .expect("PHP exit is an execution result");
    assert_eq!(exited.exit_status(), 42);

    let syntax_error = php
        .execute_cli(CliRequest::new().build_inline(b"echo (".to_vec()))
        .expect("PHP syntax error is an execution result");
    assert_eq!(syntax_error.exit_status(), 255);

    let info = php
        .execute_cli(CliRequest::new().build_info())
        .expect("info command must execute");
    assert_eq!(info.exit_status(), 0);
    assert!(
        info.body_string()
            .contains("PHP Version")
    );

    let modules = php
        .execute_cli(CliRequest::new().build_modules())
        .expect("modules command must execute");
    assert_eq!(modules.exit_status(), 0);
    assert!(
        modules
            .body_string()
            .starts_with("[PHP Modules]\n")
    );
    assert!(
        modules
            .body_string()
            .contains("\n[Zend Modules]\n")
    );

    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/hello.php");
    let lint = php
        .execute_cli(
            CliRequest::new()
                .build_lint(&path)
                .expect("lint fixture must exist"),
        )
        .expect("lint command must execute");
    assert_eq!(lint.exit_status(), 0);
    assert!(
        lint.body_string()
            .contains("No syntax errors detected in")
    );

    stdin_source_and_lint_preserve_host_descriptor(&php);
}

fn stdin_source_and_lint_preserve_host_descriptor(php: &RiphtSapi) {
    {
        let _stdin = StdinReplacement::with_source(b"<?php echo \"\xff\";");
        let result = php
            .execute_cli(CliRequest::new().build_stdin())
            .expect("stdin source must execute");
        assert_eq!(result.exit_status(), 0);
        assert_eq!(result.body(), [0xff]);

        // SAFETY: F_GETFD only reads descriptor flags.
        assert!(unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_GETFD) } >= 0);
    }

    let before = descriptors();
    for _ in 0..12 {
        let _stdin = StdinReplacement::with_source(b"<?php echo 'ok';");
        let result = php
            .execute_cli(CliRequest::new().build_stdin())
            .expect("repeated stdin source must execute");
        assert_eq!(result.body(), b"ok");
    }
    assert_eq!(descriptors(), before, "stdin source leaked a descriptor");

    {
        let _stdin = StdinReplacement::with_source(b"<?php function () {");
        let lint = php
            .execute_cli(CliRequest::new().build_lint_stdin())
            .expect("syntax failure is a PHP result");
        assert_eq!(lint.exit_status(), 255);
        assert!(
            lint.body_string()
                .contains("Errors parsing Standard input code")
        );

        // SAFETY: F_GETFD only reads descriptor flags.
        assert!(unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_GETFD) } >= 0);
    }
}
