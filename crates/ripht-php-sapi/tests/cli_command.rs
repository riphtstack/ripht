#![cfg(unix)]

mod support;

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::rc::Rc;
use std::sync::OnceLock;

use ripht_php_sapi::{
    CliLineAction, CliRequest, Engine, ExecutionResult, SapiConfig, WebRequest,
};
use support::php_script_path;

fn engine() {
    static CONFIGURED: OnceLock<()> = OnceLock::new();
    CONFIGURED.get_or_init(|| {
        Engine::configure(
            SapiConfig::new()
                .sapi_name("cli")
                .pretty_name("Command Line Interface"),
        )
        .expect("CLI configuration must be valid");
    });

    Engine::start().expect("PHP must initialize");
}

struct StdinReplacement {
    original: OwnedFd,
}

impl StdinReplacement {
    fn with_source(source: &[u8]) -> Self {
        let original = std::io::stdin()
            .as_fd()
            .try_clone_to_owned()
            .expect("test process stdin must be open");
        let (reader, mut writer) = std::io::pipe().expect("create a pipe");
        writer
            .write_all(source)
            .expect("pipe write must succeed");
        // SAFETY: `reader` is open, and fd 0 is this process's stdin, which
        // `drop` puts back.
        let replaced =
            unsafe { libc::dup2(reader.as_raw_fd(), libc::STDIN_FILENO) };
        assert_eq!(replaced, 0);

        Self { original }
    }
}

impl Drop for StdinReplacement {
    fn drop(&mut self) {
        // SAFETY: `original` is open, and no PHP request remains active when
        // the guard drops.
        let restored = unsafe {
            libc::dup2(self.original.as_raw_fd(), libc::STDIN_FILENO)
        };
        assert_eq!(restored, 0);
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
    engine();

    let inline = Engine::execute_cli(
        CliRequest::new()
            .arg(vec![0xff, 0x80])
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
    let streaming = Engine::execute_cli_streaming(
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

    let exited = Engine::execute_cli(
        CliRequest::new().build_inline(b"exit(42);".to_vec()),
    )
    .expect("PHP exit is an execution result");
    assert_eq!(exited.exit_status(), 42);

    let syntax_error =
        Engine::execute_cli(CliRequest::new().build_inline(b"echo (".to_vec()))
            .expect("PHP syntax error is an execution result");
    assert_eq!(syntax_error.exit_status(), 255);

    let info = Engine::execute_cli(CliRequest::new().build_info())
        .expect("info command must execute");
    assert_eq!(info.exit_status(), 0);
    assert!(
        info.text()
            .contains("PHP Version")
    );

    let modules = Engine::execute_cli(CliRequest::new().build_modules())
        .expect("modules command must execute");
    assert_eq!(modules.exit_status(), 0);
    assert!(
        modules
            .text()
            .starts_with("[PHP Modules]\n")
    );
    assert!(
        modules
            .text()
            .contains("\n[Zend Modules]\n")
    );

    let path = php_script_path("hello.php");
    let lint = Engine::execute_cli(
        CliRequest::new()
            .build_lint(&path)
            .expect("lint fixture must exist"),
    )
    .expect("lint command must execute");
    assert_eq!(lint.exit_status(), 0);
    assert!(
        lint.text()
            .contains("No syntax errors detected in")
    );

    stdin_source_and_lint_preserve_host_descriptor();
}

fn stdin_source_and_lint_preserve_host_descriptor() {
    {
        let _stdin = StdinReplacement::with_source(b"<?php echo \"\xff\";");
        let result = Engine::execute_cli(CliRequest::new().build_stdin())
            .expect("stdin source must execute");
        assert_eq!(result.exit_status(), 0);
        assert_eq!(result.body(), [0xff]);

        // SAFETY: F_GETFD only reads descriptor flags.
        assert!(unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_GETFD) } >= 0);
    }

    let before = descriptors();
    for _ in 0..12 {
        let _stdin = StdinReplacement::with_source(b"<?php echo 'ok';");
        let result = Engine::execute_cli(CliRequest::new().build_stdin())
            .expect("repeated stdin source must execute");
        assert_eq!(result.body(), b"ok");
    }
    assert_eq!(descriptors(), before, "stdin source leaked a descriptor");

    {
        let _stdin = StdinReplacement::with_source(b"<?php function () {");
        let lint = Engine::execute_cli(CliRequest::new().build_lint_stdin())
            .expect("syntax failure is a PHP result");
        assert_eq!(lint.exit_status(), 255);
        assert!(
            lint.text()
                .contains("Errors parsing Standard input code")
        );

        // SAFETY: F_GETFD only reads descriptor flags.
        assert!(unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_GETFD) } >= 0);
    }
}

#[test]
fn a_program_a_stdin_script_starts_inherits_no_copy_of_its_source() {
    engine();
    let list = "echo shell_exec('ls /dev/fd');";

    let _stdin =
        StdinReplacement::with_source(format!("<?php {list}").as_bytes());
    let from_stdin = Engine::execute_cli(CliRequest::new().build_stdin())
        .expect("stdin source must execute");
    let inline = Engine::execute_cli(CliRequest::new().build_inline(list))
        .expect("inline command must execute");

    assert_eq!(from_stdin.text(), inline.text());
}

/// What the script at `path` reads about its own file, as JSON.
fn file_facts(path: &Path) -> String {
    let file = path.metadata().unwrap();
    let owner = std::process::Command::new("id")
        .args(["-un", &file.uid().to_string()])
        .output()
        .expect("id names the owner");
    let owner = String::from_utf8(owner.stdout).unwrap();
    format!(
        "[{},{},{},\"{}\"]",
        file.mtime(),
        file.ino(),
        file.uid(),
        owner.trim_end()
    )
}

#[test]
fn a_script_reads_the_facts_of_its_own_file() {
    engine();

    // Relative, and the script changes the directory first.
    let script = Path::new("tests/php_scripts/script_file_facts.php");
    let directory = tempfile::tempdir().unwrap();
    let copy = directory
        .path()
        .join("copy.php");
    std::fs::copy(script, &copy).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&copy)
        .unwrap()
        .set_modified(
            std::time::UNIX_EPOCH
                + std::time::Duration::from_secs(1_577_934_245),
        )
        .unwrap();
    // SAFETY: getuid only reads the process's user.
    let no_file = format!("[false,false,{},\"\"]", unsafe { libc::getuid() });
    let code = std::fs::read(script).unwrap();

    // The script's `chdir()` moves this process.
    let caller_directory = std::env::current_dir().unwrap();
    let text = |result: Result<ExecutionResult, _>| {
        std::env::set_current_dir(&caller_directory).unwrap();
        result.unwrap().text()
    };
    let run = |context| text(Engine::execute(context));
    let command = |command| text(Engine::execute_cli(command));

    assert_eq!(
        run(CliRequest::new()
            .build(script)
            .unwrap()),
        file_facts(script)
    );
    assert_eq!(
        run(WebRequest::get()
            .build(&copy)
            .unwrap()),
        file_facts(&copy)
    );
    assert_eq!(
        command(CliRequest::new().build_inline(code["<?php".len()..].to_vec())),
        no_file
    );
    {
        let _stdin = StdinReplacement::with_source(&code);
        assert_eq!(command(CliRequest::new().build_stdin()), no_file);
    }
    {
        let _stdin = StdinReplacement::with_source(b"line");
        let each = CliLineAction::Script(copy.clone());
        assert_eq!(
            command(CliRequest::new().build_line_loop(None, Some(each), None)),
            file_facts(&copy)
        );
    }
}
