//! A program that calls `run_if_named_php` first, started as itself and through a link named
//! `php`.

use std::error::Error;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output, Stdio};

use ripht::command::run_if_named_php;

fn main() -> Result<ExitCode, Box<dyn Error>> {
    if let Some(code) = run_if_named_php() {
        return Ok(code);
    }
    if Path::new(&std::env::args_os().next().unwrap_or_default()).file_stem()
        == Some("cedar".as_ref())
    {
        println!("Cedar started");
        return Ok(ExitCode::SUCCESS);
    }

    let root = tempfile::tempdir()?;
    let root = root.path();
    another_name_starts_the_program(root)?;
    php_runs_code_and_scripts(root)?;
    php_binary_starts_php_again(root)?;
    a_missing_script_and_an_unknown_option_end_as_with_php(root)?;
    the_development_server_is_refused(root)?;
    a_script_can_set_the_process_title(root)?;
    #[cfg(unix)]
    a_reader_that_leaves_ends_php_silently(root)?;
    eprintln!("run_if_named_php: passed");
    Ok(ExitCode::SUCCESS)
}

fn another_name_starts_the_program(root: &Path) -> io::Result<()> {
    let output = run(&linked(root, "cedar")?, &["-r", "echo 1;"])?;

    assert_eq!(text(&output.stdout), "Cedar started\n", "{output:?}");
    Ok(())
}

fn php_runs_code_and_scripts(root: &Path) -> io::Result<()> {
    let php = linked(root, "php")?;

    let output = run(&php, &["-r", "echo PHP_SAPI, '|', PHP_BINARY;"])?;
    assert_eq!(text(&output.stdout), format!("cli|{}", php.display()));
    assert_eq!(output.status.code(), Some(0), "{output:?}");

    let script = root.join("monthly report.php");
    fs::write(&script, "<?php echo implode(',', $argv); exit(7);")?;
    let script = script.to_str().expect("a UTF-8 path");
    let output = run(&php, &["-d", "precision=3", script, "--dry-run"])?;
    assert_eq!(text(&output.stdout), format!("{script},--dry-run"));
    assert_eq!(output.status.code(), Some(7), "{output:?}");

    let output = run(&php, &["-l", script])?;
    assert_eq!(
        text(&output.stdout),
        format!("No syntax errors detected in {script}\n")
    );
    Ok(())
}

fn php_binary_starts_php_again(root: &Path) -> io::Result<()> {
    let code = "passthru('\"' . PHP_BINARY . '\" -r \"echo 6 * 7;\"');";

    let output = run(&linked(root, "php8.5")?, &["-r", code])?;

    assert_eq!(text(&output.stdout), "42", "{output:?}");
    Ok(())
}

fn a_missing_script_and_an_unknown_option_end_as_with_php(root: &Path) -> io::Result<()> {
    let php = linked(root, "php")?;

    for arguments in [&["missing.php"][..], &["-l", "missing.php"]] {
        let output = run(&php, arguments)?;
        assert_eq!(
            text(&output.stderr),
            "Could not open input file: missing.php\n"
        );
        assert_eq!(output.status.code(), Some(1), "{output:?}");
    }

    let output = run(&php, &["--trace", "greet"])?;
    assert!(text(&output.stdout).starts_with("Usage: php"), "{output:?}");
    assert_eq!(output.status.code(), Some(1), "{output:?}");

    let output = run(&php, &["-h"])?;
    assert!(text(&output.stdout).starts_with("Usage: php"), "{output:?}");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    Ok(())
}

fn the_development_server_is_refused(root: &Path) -> io::Result<()> {
    let output = run(&linked(root, "php")?, &["-S", "127.0.0.1:0"])?;

    assert_eq!(
        text(&output.stderr),
        "This program has no development server.\n"
    );
    assert_eq!(text(&output.stdout), "");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    Ok(())
}

fn a_script_can_set_the_process_title(root: &Path) -> io::Result<()> {
    let code = "var_dump(cli_set_process_title('cedar report'), cli_get_process_title());";

    let output = run(&linked(root, "php")?, &["-r", code])?;

    assert_eq!(
        text(&output.stdout),
        "bool(true)\nstring(12) \"cedar report\"\n"
    );
    Ok(())
}

#[cfg(unix)]
fn a_reader_that_leaves_ends_php_silently(root: &Path) -> io::Result<()> {
    let (reader, writer) = io::pipe()?;
    drop(reader);

    let output = Command::new(linked(root, "php")?)
        .args(["-r", "echo 'report'; exit(3);"])
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::piped())
        .output()?;

    assert_eq!(text(&output.stderr), "");
    assert_eq!(output.status.code(), Some(255), "{output:?}");
    Ok(())
}

/// This test's program under another name.
fn linked(root: &Path, name: &str) -> io::Result<PathBuf> {
    let link = root.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    if link.exists() {
        return Ok(link);
    }
    let program = std::env::current_exe()?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(program, &link)?;
    #[cfg(windows)]
    fs::copy(program, &link)?;
    Ok(link)
}

fn run(program: &Path, arguments: &[&str]) -> io::Result<Output> {
    Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .output()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}
