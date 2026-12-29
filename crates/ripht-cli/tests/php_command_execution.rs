//! Differential PHP command tests against an installed stock CLI binary.

#![cfg(unix)]

mod support;

use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::Duration;

use support::{
    exit_within, finish_within, isolated_command, output_within, stock_php, without_repeat,
};

const CASE_DEADLINE: Duration = Duration::from_secs(60);

fn ripht() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ripht"))
}

fn run_bounded(
    binary: &Path,
    args: &[OsString],
    input: Option<&[u8]>,
    cwd: Option<&Path>,
) -> Output {
    // Stock php gets the same variables, so its `$_SERVER` keys match `ripht`'s.
    let home = tempfile::tempdir().expect("temporary home");
    let mut command = isolated_command(binary, home.path());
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
    let writer = input.map(|input| {
        let mut stdin = child.stdin.take().expect("stdin pipe");
        let bytes = input.to_vec();
        thread::spawn(move || stdin.write_all(&bytes))
    });
    let output = finish_within(child, CASE_DEADLINE);
    if let Some(writer) = writer
        && let Err(error) = writer.join().expect("stdin writer")
    {
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    }

    output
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
fn a_deleted_working_directory_runs_what_php_runs() {
    let scripts = tempfile::tempdir().expect("script directory");
    let script = scripts.path().join("answer.php");
    fs::write(
        &script,
        "<?php var_dump(getcwd()); echo $argv[1] ?? 'none';",
    )
    .expect("script");
    let script = script.to_str().expect("UTF-8 script path");

    for args in [
        &["-r", "var_dump(getcwd()); exit(3);"][..],
        &["-n", script, "one"],
        &["-n", "-f", script],
        &["answer.php"],
        &["-l", script],
        &["-l", "answer.php"],
        &["-B", "echo 'begin';", "-f", "answer.php"],
        &["-v"],
    ] {
        let stock = run_in_a_deleted_directory(&stock_php(), &[], args);
        let ripht = run_in_a_deleted_directory(&ripht(), &["run"], args);

        assert_eq!(
            ripht.status.code(),
            stock.status.code(),
            "{args:?}: {ripht:?}"
        );
        assert_eq!(
            String::from_utf8_lossy(&ripht.stderr),
            String::from_utf8_lossy(&stock.stderr),
            "{args:?}"
        );
        if args != ["-v"] {
            assert_eq!(
                String::from_utf8_lossy(&ripht.stdout),
                String::from_utf8_lossy(&stock.stdout),
                "{args:?}"
            );
        }
    }
}

#[test]
fn what_needs_the_working_directory_says_when_it_is_gone() {
    for args in [
        &["-S", "127.0.0.1:0"][..],
        &["--child-entry", "App\\Task::run", "-r", "1;"],
    ] {
        let output = run_in_a_deleted_directory(&ripht(), &["run"], args);

        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            "error: Ripht could not open the working directory.\n  [os] No such file or directory (os error 2)\n",
            "{args:?}"
        );
    }
}

/// `program`'s output when its working directory is gone before it starts.
fn run_in_a_deleted_directory(program: &Path, command: &[&str], args: &[&str]) -> Output {
    let home = tempfile::tempdir().expect("temporary home");
    let directory = home.path().join("deleted");
    fs::create_dir(&directory).expect("working directory");
    let mut shell = isolated_command("/bin/sh", home.path());
    shell
        .args(["-c", "rmdir \"$PWD\" && exec \"$@\"", "sh"])
        .arg(program)
        .args(command)
        .args(args)
        .current_dir(&directory)
        .stdin(Stdio::null());

    output_within(&mut shell, CASE_DEADLINE)
}

#[test]
fn selected_command_trace_uses_stderr_without_changing_php_output_or_exit() {
    let directory = tempfile::tempdir().expect("fixture directory");
    let script = directory.path().join("trace.php");
    fs::write(
        &script,
        b"<?php function selected() { echo 'payload'; } function omitted() { echo \"\\0tail\"; } selected(); omitted(); fwrite(STDERR, 'script stderr'); exit(23);",
    )
    .expect("script");

    let args = [OsString::from("run"), script.clone().into_os_string()];
    let baseline = run_bounded(&ripht(), &args, None, None);
    let traced = run_bounded(
        &ripht(),
        &[
            "run".into(),
            "--trace=selected".into(),
            "--trace=omitted".into(),
            "--trace-exclude=omitted".into(),
            script.into_os_string(),
        ],
        None,
        None,
    );

    assert_eq!(traced.status.code(), Some(23));
    assert_eq!(traced.status.code(), baseline.status.code());
    assert_eq!(traced.stdout, baseline.stdout);
    assert!(traced.stderr.starts_with(&baseline.stderr));
    let tree = &traced.stderr[baseline.stderr.len()..];
    assert!(
        String::from_utf8_lossy(tree)
            .contains("\n--- Function trace (1 selected calls) ---\n#0 [fiber ")
    );
    assert!(String::from_utf8_lossy(tree).contains("] selected ("));
    assert!(!String::from_utf8_lossy(tree).contains("omitted ("));
}

#[test]
fn command_trace_flags_after_script_remain_program_arguments() {
    let directory = tempfile::tempdir().expect("fixture directory");
    let script = directory.path().join("args.php");
    fs::write(&script, b"<?php echo $argv[1], '|', $argv[2];").expect("script");

    let traced = run_bounded(
        &ripht(),
        &[
            "run".into(),
            "--trace=strlen".into(),
            script.into_os_string(),
            "--trace=script-argument".into(),
            "--trace-exclude=also-script".into(),
        ],
        None,
        None,
    );

    assert_eq!(traced.status.code(), Some(0));
    assert_eq!(
        traced.stdout,
        b"--trace=script-argument|--trace-exclude=also-script"
    );
    assert!(String::from_utf8_lossy(&traced.stderr).contains("no matching calls"));
}

#[test]
fn malformed_command_trace_pattern_prevents_script_execution() {
    let directory = tempfile::tempdir().expect("fixture directory");
    let marker = directory.path().join("executed");
    let script = directory.path().join("trace.php");
    let pattern = format!("--trace={}", "x".repeat(1024));
    fs::write(
        &script,
        format!("<?php file_put_contents({marker:?}, 'ran');"),
    )
    .expect("script");

    let result = run_bounded(
        &ripht(),
        &["run".into(), pattern.into(), script.into_os_string()],
        None,
        None,
    );

    assert!(!result.status.success());
    assert!(!marker.exists());
    assert!(String::from_utf8_lossy(&result.stderr).contains("pattern rejected"));
}

#[test]
fn command_trace_reports_display_omissions_and_bounds_indentation() {
    let result = run_bounded(
        &ripht(),
        &[
            "run".into(),
            "--trace=selected".into(),
            "-r".into(),
            "function selected($depth) { if ($depth > 0) selected($depth - 1); } selected(230);"
                .into(),
        ],
        None,
        None,
    );

    assert_eq!(result.status.code(), Some(0));
    assert!(result.stdout.is_empty());
    let tree = String::from_utf8_lossy(&result.stderr);
    assert!(tree.contains("Function trace (231 selected calls)"));
    assert!(tree.contains("31 recorded calls omitted from display"));
    assert!(tree.contains("… #"));
    assert!(!tree.contains("calls omitted by tracer"));
}

#[test]
fn command_trace_reports_tracer_drops_separately_from_display_omissions() {
    let result = run_bounded(
        &ripht(),
        &[
            "run".into(),
            "--trace=selected".into(),
            "-r".into(),
            "function selected() {} for ($index = 0; $index < 4100; $index++) selected();".into(),
        ],
        None,
        None,
    );

    assert_eq!(result.status.code(), Some(0));
    let tree = String::from_utf8_lossy(&result.stderr);
    assert!(tree.contains("Function trace (4100 selected calls)"));
    assert!(tree.contains("recorded calls omitted from display"));
    assert!(tree.contains("calls omitted by tracer"));
}

#[test]
fn command_trace_groups_resumed_fiber_calls_under_their_actual_parent() {
    let directory = tempfile::tempdir().expect("fixture directory");
    let script = directory.path().join("fibers.php");
    fs::write(
        &script,
        r#"<?php
declare(strict_types=1);

namespace FiberTrace;

function first_child(): void
{
}

function second_child(): void
{
}

function first_after(): void
{
}

function second_after(): void
{
}

function first_root(): void
{
    first_child();
    \Fiber::suspend();
    first_after();
}

function second_root(): void
{
    second_child();
    \Fiber::suspend();
    second_after();
}

$first = new \Fiber(first_root(...));
$second = new \Fiber(second_root(...));
$first->start();
$second->start();
$first->resume();
$second->resume();
"#,
    )
    .expect("script");

    let result = run_bounded(
        &ripht(),
        &[
            "run".into(),
            "--trace=FiberTrace\\*".into(),
            script.into_os_string(),
        ],
        None,
        None,
    );

    assert_eq!(result.status.code(), Some(0));
    let tree = String::from_utf8_lossy(&result.stderr);
    let lines = tree.lines().collect::<Vec<_>>();
    let line = |name: &str| {
        lines
            .iter()
            .copied()
            .find(|entry| entry.contains(name))
            .expect("selected call in trace")
    };
    let first_root = line("FiberTrace\\first_root (");
    let second_root = line("FiberTrace\\second_root (");
    let first_after = line("FiberTrace\\first_after (");
    let second_after = line("FiberTrace\\second_after (");
    fn call_id(entry: &str) -> &str {
        entry.trim_start().split_once(' ').expect("call id").0
    }

    fn fiber(entry: &str) -> &str {
        entry
            .split_once("fiber ")
            .expect("fiber label")
            .1
            .split_once(',')
            .expect("fiber boundary")
            .0
    }

    assert!(first_after.contains(&format!("parent {}]", call_id(first_root))));
    assert!(second_after.contains(&format!("parent {}]", call_id(second_root))));
    assert_eq!(fiber(first_after), fiber(first_root));
    assert_eq!(fiber(second_after), fiber(second_root));
    assert_ne!(fiber(first_root), fiber(second_root));
    assert!(tree.find("FiberTrace\\first_after (") < tree.find("FiberTrace\\second_root ("));
}

#[test]
fn command_trace_stderr_failure_keeps_php_exit_status() {
    let home = tempfile::tempdir().expect("temporary home");
    let mut child = isolated_command(ripht(), home.path())
        .args([
            "run",
            "--trace=selected",
            "-r",
            "function selected() {} selected(); exit(23);",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("PHP command starts");

    drop(child.stderr.take());

    let status = exit_within(&mut child, CASE_DEADLINE);

    assert_eq!(status.code(), Some(23));
}

#[test]
fn run_help_documents_pre_action_trace_flags() {
    let result = run_bounded(&ripht(), &["help".into(), "run".into()], None, None);

    assert_eq!(result.status.code(), Some(0));
    let help = String::from_utf8_lossy(&result.stdout);
    assert!(help.contains("--trace PATTERN"));
    assert!(help.contains("--trace-exclude PATTERN"));
    assert!(help.contains("before the PHP action"));
}

fn os(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

/// `ripht run`'s output with its usage text's command name read as `php`'s and
/// without the options that only Ripht has, which come last.
fn as_php(mut output: Output) -> Output {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let php_s = stdout
        .split_once("Ripht options (")
        .map_or(&*stdout, |(php_s, _)| php_s);
    output.stdout = php_s.replace("ripht run", "php").into_bytes();
    output
}

#[test]
fn help_and_option_errors_match_stock_php() {
    let empty = tempfile::tempdir().expect("directory without php.ini");
    for args in [
        &["-h"][..],
        &["--help"],
        &["-?"],
        &["--usage"],
        &["-h", "-v"],
        &["-h", "-i"],
        &["-h", "-f", "/dev/null"],
        &["-h", "-x"],
        &["-a", "-h"],
        &["-x"],
        &["-n", "-x"],
        &["-nx"],
        &["--foo"],
        &["-r"],
        &["-n", "-r"],
    ] {
        let (mut stock, ripht) = pair(&os(args), None, Some(empty.path()));
        stock.stdout = without_repeat(stock.stdout).into_bytes();
        assert_same_streams(&stock, &as_php(ripht));
    }

    // php writes the option's own byte, UTF-8 or not.
    use std::os::unix::ffi::OsStringExt;
    let (stock, ripht) = pair(
        &[OsString::from_vec(vec![b'-', 0xff])],
        None,
        Some(empty.path()),
    );
    assert_eq!(ripht.stderr, stock.stderr);
}

#[test]
fn version_and_ini_match_stock_php() {
    let empty = tempfile::tempdir().expect("directory without php.ini");
    for args in [
        &["-v"][..],
        &["--version"],
        &["-v", "-h"],
        &["-v", "-x"],
        &["--ini"],
    ] {
        let (stock, ripht) = pair(&os(args), None, Some(empty.path()));
        assert_same_streams(&stock, &ripht);
    }
}

#[test]
fn compatibility_flags_separator_and_missing_scripts_match_stock_php() {
    let directory = tempfile::tempdir().expect("script directory");
    fs::write(
        directory.path().join("s.php"),
        "<?php echo 'script:', implode(',', array_slice($argv, 1));",
    )
    .expect("write s.php");
    fs::write(directory.path().join("bad.php"), "<?php echo (;").expect("write bad.php");
    for args in [
        &["-q", "-r", "echo 1;"][..],
        &["-C", "-r", "echo 1;"],
        &["--", "s.php", "a"],
        &["s.php", "--", "a"],
        &["missing.php"],
        &["-f", "missing.php"],
        &["-r", "echo 1;", "-r", "echo 2;"],
        &["-f", "a.php", "-f", "b.php"],
        &["-r", "echo 1;", "-f", "x.php"],
        &["-l", "s.php", "bad.php"],
        &["-l", "bad.php", "s.php"],
        &["-l", "s.php", "missing.php", "s.php"],
        &["-l", "missing.php"],
        &["-f", "missing.php", "-r", "echo 7;"],
        &["-f", "s.php", "-r", "echo 7;"],
        &["--ini", "missing"],
        &["--rf", "strlen", "missing.php"],
        &["-a", "-v"],
    ] {
        let (stock, ripht) = pair(&os(args), Some(b""), Some(directory.path()));
        assert_same_streams(&stock, &as_php(ripht));
    }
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
        b"<?php foreach ([$argv[0], $argv[1], $_SERVER['PHP_SELF'], $_SERVER['SCRIPT_NAME'], $_SERVER['SCRIPT_FILENAME'], $_SERVER['PATH_TRANSLATED']] as $value) { echo bin2hex($value), '|'; } echo bin2hex(stream_get_contents(STDIN)); fwrite(STDERR, 'from stderr'); error_log('from the log'); exit(300);",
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

/// `php /dev/stdin`, `php <(printf …)` and a FIFO: none of them is a file that
/// can be read twice.
#[test]
fn a_script_from_a_pipe_matches_stock_php() {
    let directory = tempfile::tempdir().expect("fixture directory");
    let script = "#!/usr/bin/env php\n<?php\n\
        echo __FILE__, '|', __LINE__, '|', implode(',', $argv), '|', $_SERVER['SCRIPT_FILENAME'], '|', \
        count(get_included_files()), '|', getcwd(); trigger_error('noticed'); exit(7);";
    let fifo = directory.path().join("script");
    nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).expect("create the FIFO");
    let in_bash = format!(
        "\"$0\" \"$@\" <(printf '%s' \"{script}\") one",
        script = script.replace('$', "\\$")
    );
    let run = |program: &Path, command: &[&str]| {
        let run = |arguments: &[&str], input: Option<&[u8]>| {
            let arguments = os(&[command, arguments].concat());
            run_bounded(program, &arguments, input, Some(directory.path()))
        };
        let writer = thread::spawn({
            let fifo = fifo.clone();
            move || fs::write(fifo, script)
        });
        let from_fifo = run(&["script", "one"], None);
        let written = writer.join().expect("the FIFO's writer");
        let program = program.to_str().expect("UTF-8 program path");
        let bash = [&["-c", &in_bash, program], command].concat();

        [
            run(&["/dev/stdin", "one"], Some(script.as_bytes())),
            from_fifo,
            run_bounded(
                Path::new("/bin/bash"),
                &os(&bash),
                None,
                Some(directory.path()),
            ),
        ]
        .map(|output| {
            let text = [output.stdout, output.stderr].map(|text| without_pipe_numbers(&text));
            (output.status.code(), text)
        })
        .into_iter()
        .chain([(Some(i32::from(written.is_ok())), Default::default())])
        .collect::<Vec<_>>()
    };

    let stock = run(&stock_php(), &[]);
    assert_eq!(stock[0].0, Some(7));
    assert_eq!(run(&ripht(), &["run"]), stock);
}

/// Linux opens no socket by its path, `/dev/stdin` included.
#[cfg(target_os = "macos")]
#[test]
fn a_script_from_a_socket_runs() {
    let home = tempfile::tempdir().expect("temporary home");
    let (mut writer, input) = std::os::unix::net::UnixStream::pair().expect("socket pair");
    writer.write_all(b"<?php echo 'ran';").expect("script");
    drop(writer);

    let output = output_within(
        isolated_command(ripht(), home.path())
            .args(["run", "/dev/stdin"])
            .stdin(std::os::fd::OwnedFd::from(input)),
        CASE_DEADLINE,
    );

    assert_eq!(output.stdout, b"ran");
    assert_eq!(output.status.code(), Some(0));
}

#[test]
fn a_directory_is_not_a_script() {
    let directory = tempfile::tempdir().expect("fixture directory");

    let output = run_bounded(&ripht(), &os(&["run", "."]), None, Some(directory.path()));

    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(
        printed.contains("Failed opening required '.'"),
        "{output:?}"
    );
    assert_eq!(output.status.code(), Some(255));
}

/// Linux names a pipe after a process and a number, as in `/proc/8104/fd/pipe:[44444730]`.
fn without_pipe_numbers(text: &[u8]) -> String {
    String::from_utf8_lossy(text)
        .split_inclusive(['|', ' '])
        .map(|part| {
            if part.starts_with("/proc/") {
                part.replace(|character: char| character.is_ascii_digit(), "")
            } else {
                part.to_owned()
            }
        })
        .collect()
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

/// Occurrences of `needle` across both streams of one run.
fn diagnostic_count(output: &Output, needle: &str) -> usize {
    [&output.stdout, &output.stderr]
        .into_iter()
        .map(|stream| String::from_utf8_lossy(stream).matches(needle).count())
        .sum()
}

fn assert_same_streams(stock: &Output, ripht: &Output) {
    assert_eq!(
        String::from_utf8_lossy(&ripht.stdout),
        String::from_utf8_lossy(&stock.stdout),
        "stdout differs from stock PHP"
    );
    assert_eq!(
        String::from_utf8_lossy(&ripht.stderr),
        String::from_utf8_lossy(&stock.stderr),
        "stderr differs from stock PHP"
    );
    assert_eq!(ripht.status.code(), stock.status.code());
}

#[test]
fn warning_prints_one_diagnostic_on_the_stock_stream() {
    let warning = "trigger_error('w', E_USER_WARNING);";

    let (stock, ripht) = pair(&["-n".into(), "-r".into(), warning.into()], None, None);
    assert_same_streams(&stock, &ripht);
    assert_eq!(diagnostic_count(&ripht, "Warning: w in"), 1);
    assert!(
        String::from_utf8_lossy(&ripht.stdout)
            .contains("\nWarning: w in Command line code on line 1\n")
    );

    let (stock, ripht) = pair(&["-r".into(), warning.into()], None, None);
    assert_same_streams(&stock, &ripht);
}

#[test]
fn error_ini_defaults_match_stock_php() {
    let probe = "var_dump(ini_get('display_errors'), ini_get('log_errors'), ini_get('error_log'), error_reporting());";

    for args in [
        vec!["-n".into(), "-r".into(), probe.into()],
        vec!["-r".into(), probe.into()],
    ] {
        let (stock, ripht) = pair(&args, None, None);
        assert_same_streams(&stock, &ripht);
    }
}

#[test]
fn uncaught_fatal_prints_once() {
    let (stock, ripht) = pair(
        &["-n".into(), "-r".into(), "undefined_fn();".into()],
        None,
        None,
    );

    assert_same_streams(&stock, &ripht);
    assert_eq!(ripht.status.code(), Some(255));
    assert_eq!(diagnostic_count(&ripht, "Fatal error: Uncaught Error"), 1);
}

#[test]
fn fatal_inside_a_fiber_prints_once_with_its_location() {
    let directory = tempfile::tempdir().expect("fixture directory");
    let script = fs::canonicalize(directory.path())
        .expect("fixture directory path")
        .join("fiber_fatal.php");
    fs::write(
        &script,
        b"<?php\n$fiber = new Fiber(function (): void {\n    undefined_fn();\n});\n$fiber->start();\n",
    )
    .expect("script");

    let args = vec!["-n".into(), script.clone().into_os_string()];
    let (stock, ripht) = pair(&args, None, Some(directory.path()));

    assert_same_streams(&stock, &ripht);
    assert_eq!(ripht.status.code(), Some(255));
    assert_eq!(diagnostic_count(&ripht, "Fatal error: Uncaught Error"), 1);
    assert!(String::from_utf8_lossy(&ripht.stdout).contains(&format!(
        "Call to undefined function undefined_fn() in {}:3",
        script.display()
    )));
}

#[test]
fn log_errors_directive_restores_the_log_line() {
    let args = vec![
        "-n".into(),
        "-d".into(),
        "log_errors=1".into(),
        "-r".into(),
        "trigger_error('w', E_USER_WARNING);".into(),
    ];
    let (stock, ripht) = pair(&args, None, None);

    assert_same_streams(&stock, &ripht);
    assert!(
        String::from_utf8_lossy(&ripht.stderr)
            .contains("PHP Warning:  w in Command line code on line 1")
    );
    assert!(
        String::from_utf8_lossy(&ripht.stdout)
            .contains("\nWarning: w in Command line code on line 1\n")
    );
}

#[test]
fn display_errors_directive_and_php_ini_win_over_run_defaults() {
    let warning = "echo ini_get('display_errors'), '|', ini_get('log_errors'), \"\\n\"; trigger_error('w', E_USER_WARNING);";

    let (stock, ripht) = pair(
        &[
            "-n".into(),
            "-d".into(),
            "display_errors=0".into(),
            "-r".into(),
            warning.into(),
        ],
        None,
        None,
    );
    assert_same_streams(&stock, &ripht);
    assert_eq!(diagnostic_count(&ripht, "Warning: w in"), 0);

    let directory = tempfile::tempdir().expect("fixture directory");
    let ini = directory.path().join("php.ini");
    fs::write(&ini, b"display_errors=Off\nlog_errors=On\n").expect("ini file");
    let (stock, ripht) = pair(
        &[
            "-c".into(),
            ini.into_os_string(),
            "-r".into(),
            warning.into(),
        ],
        None,
        None,
    );
    assert_same_streams(&stock, &ripht);
    assert_eq!(diagnostic_count(&ripht, "Warning:  w in"), 1);
    assert_eq!(diagnostic_count(&ripht, "Warning: w in"), 0);
    assert!(
        String::from_utf8_lossy(&ripht.stderr)
            .contains("PHP Warning:  w in Command line code on line 1")
    );
}

#[test]
fn a_define_php_cannot_read_matches_stock_php() {
    for define in [
        "user_agent=Mozilla (x)",
        "user_agent=it's",
        "error_log=/logs/a~1",
    ] {
        let (stock, ripht) = pair(
            &os(&[
                "-d",
                define,
                "-d",
                "memory_limit=77M",
                "-r",
                r#"var_dump(ini_get("user_agent"), ini_get("error_log"), ini_get("memory_limit"));"#,
            ]),
            None,
            None,
        );
        let reports_syntax_error = |output: &Output| {
            String::from_utf8_lossy(&output.stderr).contains("PHP:  syntax error")
        };

        assert_eq!(
            String::from_utf8_lossy(&ripht.stdout),
            String::from_utf8_lossy(&stock.stdout),
            "{define}"
        );
        assert_eq!(ripht.status.code(), stock.status.code(), "{define}");
        assert_eq!(
            reports_syntax_error(&ripht),
            reports_syntax_error(&stock),
            "{define}"
        );
    }
}

/// The entry lost here is the one that turns upload progress off.
#[test]
fn a_define_php_cannot_read_leaves_upload_progress_off() {
    let directory = tempfile::tempdir().expect("fixture directory");
    let ini = directory.path().join("php.ini");
    fs::write(&ini, "session.upload_progress.enabled=1\n").expect("write php.ini");

    for define in [
        "user_agent=Mozilla (x)",
        "user_agent=it's",
        "user_agent=\"open",
    ] {
        let result = run_bounded(
            &ripht(),
            &[
                "run".into(),
                "-c".into(),
                ini.clone().into_os_string(),
                "-d".into(),
                define.into(),
                "-r".into(),
                r#"echo ini_get("session.upload_progress.enabled");"#.into(),
            ],
            None,
            None,
        );

        assert_eq!(
            String::from_utf8_lossy(&result.stdout),
            "0",
            "{define}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
}

#[test]
fn runtime_behavior_matches_stock_php() {
    let directory = tempfile::tempdir().expect("directory with a php.ini");
    let home = directory.path().join(".ripht-test-home");
    // php-cli never loads a php.ini from the working directory.
    fs::write(
        directory.path().join("php.ini"),
        "display_errors=0\nprecision=3\n",
    )
    .expect("write php.ini");
    let configured = directory.path().join("configured.ini");
    fs::write(
        &configured,
        "variables_order=GPCS\nrequest_order=G\nexpose_php=0\n",
    )
    .expect("write configured.ini");
    for code in [
        r#"exit("msg");"#,
        r#"echo getenv("RIPHT_PARITY") === ($_SERVER["RIPHT_PARITY"] ?? null) ? "same" : "diff";"#,
        r#"echo isset($_SERVER["SERVER_SOFTWARE"]) ? "set" : "unset";"#,
        r#"echo ini_get("variables_order"), "|", ini_get("request_order"), "|", ini_get("expose_php");"#,
        r#"echo ini_get("display_errors"), "|", ini_get("precision");"#,
        // php-cli's hardcoded ini block.
        r#"foreach (["register_argc_argv", "html_errors", "implicit_flush", "output_buffering", "max_execution_time", "max_input_time"] as $name) { echo ini_get($name), "|"; }"#,
        "var_dump(http_response_code());",
        r#"header("X-A: b"); var_dump(headers_list());"#,
        // SAPI.c reports a late header through the SAPI's error callback.
        r#"echo "a\n"; header("X-A: b");"#,
        // `$_SERVER` holds the environment's own PWD, in php's key order.
        r#"echo implode(",", array_keys($_SERVER)), "|", $_SERVER["PWD"] ?? "none";"#,
    ] {
        for ini in [None, Some(&configured)] {
            let mut args = Vec::new();
            if let Some(ini) = ini {
                args.push(OsString::from("-c"));
                args.push(ini.clone().into_os_string());
            }
            args.push("-r".into());
            args.push(code.into());
            let stock = {
                let mut command = isolated_command(stock_php(), &home);
                command
                    .env("RIPHT_PARITY", "probe")
                    .env("PWD", "/elsewhere");
                run_command(command, &args, directory.path())
            };
            let ripht = {
                let mut command = isolated_command(ripht(), &home);
                command
                    .env("RIPHT_PARITY", "probe")
                    .env("PWD", "/elsewhere")
                    .arg("run");
                run_command(command, &args, directory.path())
            };
            assert_same_streams(&stock, &ripht);
        }
    }
}

#[test]
fn defined_settings_match_stock_php() {
    let probe = r#"foreach (["html_errors", "implicit_flush", "max_execution_time", "max_input_time", "register_argc_argv"] as $name) { $setting = ini_get_all()[$name]; echo $name, "=", $setting["local_value"], "|", $setting["global_value"], "\n"; }"#;
    let script = tempfile::NamedTempFile::new().expect("script file");
    fs::write(&script, format!("<?php {probe}")).expect("write script");
    let defines = [
        "-d",
        "html_errors=1",
        "-d",
        "implicit_flush=0",
        "-d",
        "max_execution_time=5",
        "-d",
        "max_input_time=9",
    ];

    for defines in [&[][..], &defines] {
        for program in [
            &["-r", probe][..],
            &[script.path().to_str().expect("UTF-8 script path")],
        ] {
            let (stock, ripht) = pair(&os(&[&["-n"][..], defines, program].concat()), None, None);
            assert_same_streams(&stock, &ripht);
        }
    }
}

#[test]
fn a_configured_output_buffer_matches_stock_php() {
    let directory = tempfile::tempdir().expect("working directory");
    let home = directory.path().join(".ripht-test-home");
    let args = [
        "-d",
        "output_buffering=4096",
        "-r",
        r#"echo ini_get("output_buffering"), "|", ini_get("implicit_flush"), "|", ob_get_level();"#,
    ]
    .map(OsString::from);
    let stock = run_command(
        isolated_command(stock_php(), &home),
        &args,
        directory.path(),
    );
    let mut command = isolated_command(ripht(), &home);
    command.arg("run");

    assert_same_streams(&stock, &run_command(command, &args, directory.path()));
}

#[test]
fn cli_functions_match_stock_php() {
    let directory = tempfile::tempdir().expect("working directory");
    let home = directory.path().join(".ripht-test-home");
    let preload = directory.path().join("preload.php");
    fs::write(
        &preload,
        r#"<?php file_put_contents(__DIR__ . "/preload.out", var_export(defined("PHP_CLI_PROCESS_TITLE"), true));"#,
    )
    .expect("write preload.php");
    let preload = format!("opcache.preload={}", preload.display());
    for args in [
        &[
            "-r",
            r#"var_dump(function_exists("fastcgi_finish_request"), function_exists("dl"), function_exists("cli_set_process_title"), function_exists("cli_get_process_title"), defined("PHP_CLI_PROCESS_TITLE") ? PHP_CLI_PROCESS_TITLE : "undefined");"#,
        ][..],
        &[
            "-r",
            r#"var_dump(cli_set_process_title("ripht title probe"), cli_get_process_title()); echo trim(shell_exec("ps -o command= -p " . getmypid())), "\n";"#,
        ],
        &[
            "-r",
            // php 8.4 truncates to the argument and environment area, whose
            // size differs between the two commands; 8.5 refuses.
            r#"var_dump(cli_set_process_title(str_repeat("x", 1 << 20)));"#,
        ],
        &[
            "-d",
            "extension_dir=/nonexistent",
            "-r",
            r#"var_dump(dl("ripht_missing.so"));"#,
        ],
        &[
            "-d",
            "enable_dl=0",
            "-r",
            r#"var_dump(dl("ripht_missing.so"));"#,
        ],
        &[
            "-d",
            "error_log=/logs/a~1 (x)",
            "-d",
            "memory_limit=77M",
            "-r",
            r#"var_dump(ini_get("error_log"), ini_get("memory_limit"));"#,
        ],
        // A title long enough to reach the environment area, which moved to a copy.
        &[
            "-r",
            r#"var_dump(cli_set_process_title(str_repeat("y", 200)), getenv("RIPHT_PARITY"), $argv, trim(shell_exec('echo $RIPHT_PARITY')));"#,
        ],
        // opcache's preload request runs inside startup, before the constant.
        &[
            "-d",
            "opcache.enable_cli=1",
            "-d",
            &preload,
            "-r",
            r#"echo file_get_contents("preload.out");"#,
        ],
    ] {
        let args = args.iter().map(OsString::from).collect::<Vec<_>>();
        let mut command = isolated_command(stock_php(), &home);
        command.env("RIPHT_PARITY", "probe");
        let stock = run_command(command, &args, directory.path());
        let mut command = isolated_command(ripht(), &home);
        command.env("RIPHT_PARITY", "probe").arg("run");
        let ripht = run_command(command, &args, directory.path());
        assert_same_streams(&stock, &ripht);
    }
}

fn run_command(mut command: Command, args: &[OsString], cwd: &Path) -> Output {
    command.args(args).current_dir(cwd).stdin(Stdio::null());
    output_within(&mut command, CASE_DEADLINE)
}

/// php-cli's stdin line modes, source modes, `-e` and `-H`, each against
/// stock php with the same input.
#[test]
fn cli_modes_match_stock_php() {
    let directory = tempfile::tempdir().expect("working directory");
    fs::write(
        directory.path().join("line.php"),
        "<?php echo '[', $argi, ':', $argn, \"]\\n\";",
    )
    .expect("line.php");
    fs::write(
        directory.path().join("source.php"),
        "<?php\n// a comment\n$greeting = \"hi\";   /* block */\necho $greeting, PHP_EOL;\n",
    )
    .expect("source.php");
    let lines: &[u8] = b"alpha\r\nbeta\n\ngamma";
    let source: &[u8] = b"<?php\n# note\necho  1 + 2;\n";
    let cases: &[(&[&str], Option<&[u8]>)] = &[
        (
            &["-R", r#"echo strtoupper($argn), $argi, "\n";"#],
            Some(lines),
        ),
        (
            &[
                "-B",
                r#"echo "begin\n";"#,
                "-R",
                "echo $argn, ';';",
                "-E",
                r#"echo "end", $argi;"#,
            ],
            Some(lines),
        ),
        (&["-B", "echo 'only begin';"], Some(b"")),
        (&["-E", "echo $argi ?? 'none';"], Some(lines)),
        (&["-F", "line.php"], Some(lines)),
        (&["-F", "line.php", "--", "x"], Some(lines)),
        (&["-R", r#"echo $argn, '|', fgets(STDIN);"#], Some(lines)),
        (
            &["-R", "if ($argi === 2) exit(3); echo $argn;"],
            Some(lines),
        ),
        (
            &["-R", "echo $argv[1] ?? '-', count($argv);", "--", "one"],
            Some(lines),
        ),
        (&["-r", "echo 1;", "-R", "echo 2;"], Some(lines)),
        (&["-R", "echo 1;", "-R", "echo 2;"], Some(lines)),
        (&["-R", "echo 1;", "-F", "line.php"], Some(lines)),
        (&["-B", "echo 1;", "-B", "echo 2;"], Some(lines)),
        (&["-E", "echo 1;", "-E", "echo 2;"], Some(lines)),
        (&["-R", "echo 1;", "-f", "line.php"], Some(lines)),
        (&["-R", "echo 1;", "-r", "echo 2;"], Some(lines)),
        (&["-R", "echo 1;", "-s"], Some(lines)),
        (&["-r", "echo 1;", "-w"], None),
        (&["-F", "missing.php"], Some(lines)),
        (&["-w", "source.php"], None),
        (&["-s", "source.php"], None),
        (&["-w"], Some(source)),
        (&["-s"], Some(source)),
        (&["-w", "missing.php"], None),
        (&["-H", "-r", "echo 'hidden';"], None),
        (&["-H", "-R", "echo $argn;"], Some(lines)),
        (&["-H", "-F", "line.php"], Some(lines)),
        (&["-H", "source.php", "secret"], None),
        (
            &[
                "-e",
                "-d",
                "opcache.enable_cli=1",
                "-d",
                "opcache.file_update_protection=0",
                "-d",
                "opcache.opt_debug_level=0x10000",
                "source.php",
            ],
            None,
        ),
        (
            &[
                "-d",
                "opcache.enable_cli=1",
                "-d",
                "opcache.file_update_protection=0",
                "-d",
                "opcache.opt_debug_level=0x10000",
                "source.php",
            ],
            None,
        ),
    ];
    for (args, input) in cases {
        let args = args.iter().map(OsString::from).collect::<Vec<_>>();
        let (stock, ripht) = pair(&args, *input, Some(directory.path()));
        assert_same_streams(&stock, &ripht);
    }
}

/// `-a` runs php's own interactive shell from the readline extension. The
/// expected output is php 8.5.12 with readline (Homebrew's), since the static
/// php beside the prefix exports no shell callbacks and so has no shell.
#[test]
fn interactive_shell_is_phps_readline_shell() {
    let directory = tempfile::tempdir().expect("working directory");
    let home = directory.path().join("home");
    fs::create_dir(&home).expect("home");
    fs::write(directory.path().join("line.php"), "<?php echo \"[$argn]\";").expect("line.php");
    let input: &[u8] = b"echo 1;\nexit\necho 2;\n";
    let conflict = "Either execute direct code, process stdin or use a file.\n";
    for (args, stdout, stderr, code) in [
        (&["-a"][..], "Interactive shell\n\n1\n", "", 0),
        (&["-a", "line.php", "x"], "Interactive shell\n\n1\n", "", 0),
        (
            &["-a", "-F", "line.php"],
            "Interactive shell\n\n[echo 1;][exit][echo 2;]",
            "",
            0,
        ),
        (&["-a", "-r", "echo 1;"], conflict, "", 1),
        (&["-a", "-B", "echo 1;"], conflict, "", 1),
        (&["-r", "echo 1;", "-a"], conflict, "", 1),
        (
            &["-a", "missing.php"],
            "Interactive shell\n\n",
            "Could not open input file: missing.php\n",
            1,
        ),
    ] {
        let mut command = isolated_command(ripht(), &home.join(".ripht"));
        command
            .arg("run")
            .args(args)
            .env("HOME", &home)
            .env("TERM", "dumb")
            .current_dir(directory.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("ripht runs");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(input)
            .expect("write input");
        let output = child.wait_with_output().expect("ripht ends");
        assert_eq!(String::from_utf8_lossy(&output.stdout), stdout, "{args:?}");
        assert_eq!(String::from_utf8_lossy(&output.stderr), stderr, "{args:?}");
        assert_eq!(output.status.code(), Some(code), "{args:?}");
    }
    // The shell keeps php's history file.
    assert!(home.join(".php_history").is_file());
}

/// Stock php reads a freed stream when the loop's code closes STDIN, and
/// crashes; Ripht's loop ends at the closed stream.
#[test]
fn closing_stdin_ends_the_line_loop() {
    for (args, stdout) in [
        (&["-B", "fclose(STDIN);", "-R", "echo $argn;"][..], ""),
        (
            &["-R", "fclose(STDIN); echo $argn;", "-E", "echo '|end';"],
            "a|end",
        ),
    ] {
        let mut ripht_args = vec![OsString::from("run")];
        ripht_args.extend(args.iter().map(OsString::from));
        let output = run_bounded(&ripht(), &ripht_args, Some(b"a\nb\n"), None);
        assert_eq!(String::from_utf8_lossy(&output.stdout), stdout, "{args:?}");
        assert_eq!(
            output.status.code(),
            Some(0),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// Installed where the `extension_dir` default, the install root's
/// `lib/php/extensions`, is not UTF-8, the command refuses to start rather than
/// run without it. Linux allows such a directory name; macOS does not.
#[cfg(target_os = "linux")]
#[test]
fn an_install_root_that_is_not_utf8_refuses_to_start() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let directory = tempfile::tempdir().expect("fixture directory");
    let root = directory.path().join(OsStr::from_bytes(b"root\xff"));
    fs::create_dir_all(root.join("bin")).expect("install root");
    fs::copy(ripht(), root.join("bin/php")).expect("installed binary");
    std::os::unix::fs::symlink(&root, directory.path().join("root")).expect("link");

    let output = run_bounded(
        &directory.path().join("root/bin/php"),
        &os(&["-r", "echo 'ran';"]),
        None,
        None,
    );

    assert_eq!(output.stdout, b"");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("PHP extension directory path is not UTF-8"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_ne!(output.status.code(), Some(0));
}
