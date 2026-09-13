//! Differential PHP command tests against an installed stock CLI binary.

#![cfg(unix)]

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const CASE_DEADLINE: Duration = Duration::from_secs(10);

struct Output {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn stock_php() -> PathBuf {
    let binary = env::var_os("RIPHT_STOCK_PHP")
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("RIPHT_PHP_SAPI_PREFIX")
                .map(PathBuf::from)
                .map(|prefix| prefix.join("bin/php"))
                .filter(|candidate| candidate.is_file())
        })
        .or_else(|| {
            env::var_os("PATH").and_then(|path| {
                env::split_paths(&path)
                    .map(|directory| directory.join("php"))
                    .find(|candidate| candidate.is_file())
            })
        })
        .expect("set RIPHT_STOCK_PHP to an installed stock PHP CLI binary");
    let canonical = fs::canonicalize(&binary).expect("stock PHP binary must be readable");
    let name = canonical
        .file_name()
        .and_then(OsStr::to_str)
        .expect("stock PHP binary name must be UTF-8");

    assert!(
        name == "php" || name.starts_with("php8"),
        "stock control resolved to {canonical:?}, not a PHP CLI binary"
    );
    let probe = run_bounded(
        &binary,
        &[
            "-n".into(),
            "-r".into(),
            "echo __FILE__, '|', PHP_SAPI;".into(),
        ],
        None,
        None,
    );
    assert_eq!(probe.status.code(), Some(0));
    assert_eq!(probe.stdout, b"Command line code|cli");

    binary
}

fn ripht() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ripht"))
}

fn run_bounded(
    binary: &Path,
    args: &[OsString],
    input: Option<&[u8]>,
    cwd: Option<&Path>,
) -> Output {
    let mut command = Command::new(binary);
    command
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }

    let mut child = command.spawn().expect("PHP command starts");
    let deadline = Instant::now() + CASE_DEADLINE;
    let mut stdout = child.stdout.take().expect("stdout pipe");
    let mut stderr = child.stderr.take().expect("stderr pipe");
    let stdout_reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).expect("read stdout");
        bytes
    });
    let stderr_reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr.read_to_end(&mut bytes).expect("read stderr");
        bytes
    });

    let writer = input.map(|input| {
        let mut stdin = child.stdin.take().expect("stdin pipe");
        let bytes = input.to_vec();
        thread::spawn(move || stdin.write_all(&bytes))
    });

    let status = loop {
        if let Some(status) = child.try_wait().expect("wait for PHP") {
            break status;
        }
        if Instant::now() >= deadline {
            child.kill().expect("stop exact timed-out PHP child");
            child.wait().expect("reap timed-out PHP child");
            panic!("PHP command exceeded {CASE_DEADLINE:?}: {binary:?} {args:?}");
        }
        thread::sleep(Duration::from_millis(10));
    };
    if let Some(writer) = writer
        && let Err(error) = writer.join().expect("stdin writer")
    {
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    }

    Output {
        status,
        stdout: stdout_reader.join().expect("stdout reader"),
        stderr: stderr_reader.join().expect("stderr reader"),
    }
}

fn pair(args: &[OsString], input: Option<&[u8]>, cwd: Option<&Path>) -> (Output, Output) {
    let stock = run_bounded(&stock_php(), args, input, cwd);
    let ripht_args = std::iter::once(OsString::from("run"))
        .chain(args.iter().cloned())
        .collect::<Vec<_>>();
    let ripht = run_bounded(&ripht(), &ripht_args, input, cwd);
    (stock, ripht)
}

#[test]
fn script_arguments_stdin_and_wrapped_exit_match_stock_php() {
    let directory = tempfile::tempdir().expect("fixture directory");
    use std::os::unix::ffi::OsStringExt;

    let filename = if cfg!(target_os = "linux") {
        OsString::from_vec(b"run\xff.php".to_vec())
    } else {
        OsString::from("run.php")
    };
    let script = directory.path().join(filename);
    fs::write(
        &script,
        b"<?php echo bin2hex($argv[0]), '|', bin2hex($argv[1]), '|', bin2hex(stream_get_contents(STDIN)); fwrite(STDERR, 'from stderr'); exit(300);",
    )
    .expect("script");

    let argument = OsString::from_vec(vec![b'A', 0xff, b'Z']);
    let args = vec![script.into_os_string(), argument];
    let (stock, ripht) = pair(&args, Some(b"from stdin\0"), Some(directory.path()));

    assert_eq!(ripht.stdout, stock.stdout);
    assert_eq!(ripht.stderr, stock.stderr);
    assert_eq!(ripht.status.code(), stock.status.code());
    assert_eq!(ripht.status.code(), Some(44));

    let explicit = vec![
        OsString::from("-f"),
        args[0].clone(),
        OsString::from("--"),
        args[1].clone(),
    ];
    let (stock, ripht) = pair(&explicit, Some(b"from stdin\0"), Some(directory.path()));
    assert_eq!(ripht.stdout, stock.stdout);
    assert_eq!(ripht.stderr, stock.stderr);
    assert_eq!(ripht.status.code(), stock.status.code());
}

#[test]
fn inline_source_identity_and_program_arguments_match_stock_php() {
    let args = vec![
        "-n".into(),
        "-r".into(),
        "echo __FILE__, '|', $argv[0], '|', $argv[1], '|', $_SERVER['SCRIPT_NAME'];".into(),
        "--".into(),
        "value".into(),
    ];
    let (stock, ripht) = pair(&args, None, None);

    assert_eq!(ripht.stdout, stock.stdout);
    assert_eq!(ripht.status.code(), stock.status.code());
}

#[test]
fn piped_php_source_preserves_bytes_and_standard_input_identity() {
    let source =
        b"<?php echo __FILE__, '|', $argv[0], '|', $_SERVER['SCRIPT_NAME'], '|', \"\xff\";";
    let (stock, ripht) = pair(&[], Some(source), None);

    assert_eq!(ripht.stdout, stock.stdout);
    assert_eq!(ripht.status.code(), stock.status.code());
}

#[test]
fn explicit_zero_exit_remains_successful_for_inline_and_stdin() {
    let (stock, ripht) = pair(&["-r".into(), "exit(0);".into()], None, None);
    assert_eq!(ripht.status.code(), stock.status.code());
    assert_eq!(ripht.status.code(), Some(0));

    let (stock, ripht) = pair(&[], Some(b"<?php exit(0);"), None);
    assert_eq!(ripht.status.code(), stock.status.code());
    assert_eq!(ripht.status.code(), Some(0));

    let (stock, ripht) = pair(&["-r".into(), "function broken(".into()], None, None);
    assert_eq!(ripht.status.code(), stock.status.code());
    assert_eq!(ripht.status.code(), Some(255));

    let (stock, ripht) = pair(&[], Some(b"<?php function broken("), None);
    assert_eq!(ripht.status.code(), stock.status.code());
    assert_eq!(ripht.status.code(), Some(255));
}

#[test]
fn lint_reports_syntax_without_executing_side_effects() {
    let directory = tempfile::tempdir().expect("fixture directory");
    let marker = directory.path().join("side-effect");
    let good = directory.path().join("good.php");
    let bad = directory.path().join("bad.php");
    fs::write(
        &good,
        format!("<?php file_put_contents({marker:?}, 'ran');"),
    )
    .expect("good script");
    fs::write(&bad, b"<?php function broken( {").expect("bad script");

    for (path, expected_code) in [(good, 0), (bad, 255)] {
        let args = vec!["-l".into(), path.into_os_string()];
        let (stock, ripht) = pair(&args, None, Some(directory.path()));

        assert_eq!(ripht.status.code(), Some(expected_code));
        assert_eq!(ripht.status.code(), stock.status.code());
        assert_eq!(ripht.stdout, stock.stdout);
        assert!(!marker.exists(), "lint must not execute the script");
    }
}

#[test]
fn cli_ini_override_and_text_info_are_observable() {
    let args = vec![
        "-n".into(),
        "-d".into(),
        "memory_limit=123M".into(),
        "-r".into(),
        "echo ini_get('memory_limit'), '|', php_ini_loaded_file() === false ? 'none' : 'loaded';"
            .into(),
    ];
    let (stock, ripht) = pair(&args, None, None);

    assert_eq!(ripht.status.code(), stock.status.code());
    assert_eq!(ripht.stdout, stock.stdout);

    let (_, info) = pair(&["-n".into(), "-i".into()], None, None);
    assert_eq!(info.status.code(), Some(0));
    assert!(info.stdout.starts_with(b"phpinfo()"));
    assert!(
        !info
            .stdout
            .windows(b"<html".len())
            .any(|window| window == b"<html")
    );

    let directory = tempfile::tempdir().expect("fixture directory");
    let ini = directory.path().join("php.ini");
    fs::write(&ini, b"memory_limit=117M\n").expect("ini file");
    let (stock, ripht) = pair(
        &[
            "-c".into(),
            ini.into_os_string(),
            "-r".into(),
            "echo ini_get('memory_limit');".into(),
        ],
        None,
        None,
    );
    assert_eq!(ripht.status.code(), stock.status.code());
    assert_eq!(ripht.stdout, stock.stdout);

    let (stock, ripht) = pair(&["-n".into(), "-m".into()], None, None);
    assert_eq!(ripht.status.code(), stock.status.code());
    // The embedded SAPI registers the Ripht module; the standalone PHP CLI
    // does not. Every other module and its ordering must still match.
    let host_module = b"ripht\n";
    let modules = ripht
        .stdout
        .split_inclusive(|byte| *byte == b'\n')
        .filter(|line| *line != host_module)
        .flatten()
        .copied()
        .collect::<Vec<_>>();
    assert_eq!(
        ripht
            .stdout
            .windows(host_module.len())
            .filter(|window| *window == host_module)
            .count(),
        1
    );
    assert_eq!(modules, stock.stdout);
}
