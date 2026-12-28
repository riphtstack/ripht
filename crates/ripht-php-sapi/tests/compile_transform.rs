//! Compile transforms: Rust that rewrites or rejects a PHP file before PHP
//! compiles it.
//!
//! Its own test binary: the transforms are configured before the first
//! `start()`, and PHP boots once per process. What they do depends on the file's
//! name, so every test runs against the same engine.

#![cfg(php_linked)]

use std::path::{Path, PathBuf};
use std::sync::Once;

use ripht_php_sapi::{
    CliRequest, CompileTransform, Compiled, Engine, ExecutionResult, SapiConfig,
};
use tempfile::TempDir;

struct ByFileName;

impl CompileTransform for ByFileName {
    fn name(&self) -> &str {
        "by-name"
    }

    fn cache_key(&self) -> String {
        "1".into()
    }

    fn transform(&self, path: &Path, source: &[u8]) -> Compiled {
        let source = String::from_utf8_lossy(source);
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();

        if name.starts_with("rewrite") {
            return Compiled::Source(
                source
                    .replace("ORIGINAL", "REWRITTEN BY RUST")
                    .into_bytes(),
            );
        }

        match &*name {
            "reject.php" => Compiled::Rejected {
                line: 3,
                message: "eval is not allowed".to_owned(),
            },
            "zero_byte.php" => Compiled::Rejected {
                line: 2,
                message: "before\0after".to_owned(),
            },
            "line_zero.php" => Compiled::Rejected {
                line: 0,
                message: "nowhere in particular".to_owned(),
            },
            "adds_a_line.php" => {
                Compiled::Source(format!("{source}\n").into_bytes())
            }
            "huge.php" => {
                let mut source = source.into_owned();
                source.push_str(&" ".repeat(40 << 20));
                Compiled::Source(source.into_bytes())
            }
            "panics.php" => panic!("the transform's own bug"),
            "breaks.php" => Compiled::Source(
                source
                    .replace("return 1;", "return 1 +;")
                    .into_bytes(),
            ),
            _ => Compiled::Unchanged,
        }
    }
}

/// Runs second, so it sees what [`ByFileName`] returned.
struct Second;

impl CompileTransform for Second {
    fn name(&self) -> &str {
        "second"
    }

    fn cache_key(&self) -> String {
        "4".into()
    }

    fn transform(&self, _path: &Path, source: &[u8]) -> Compiled {
        let source = String::from_utf8_lossy(source);

        if source.contains("REWRITTEN BY RUST TWICE?") {
            Compiled::Source(
                source
                    .replace("TWICE?", "TWICE!")
                    .into_bytes(),
            )
        } else {
            Compiled::Unchanged
        }
    }
}

struct Scripts(TempDir);

impl Scripts {
    fn new() -> Self {
        Self(tempfile::tempdir().expect("a directory for the scripts"))
    }

    fn write(&self, name: &str, source: &str) -> PathBuf {
        let path = self.0.path().join(name);
        std::fs::write(&path, source).expect("the script is written");
        path
    }

    fn run(&self, name: &str, source: &str) -> ExecutionResult {
        static CONFIGURED: Once = Once::new();

        CONFIGURED.call_once(|| {
            Engine::configure(
                SapiConfig::new()
                    .ignore_php_ini(true)
                    .ini_entry("log_errors", "0")
                    .ini_entry("phar.readonly", "0")
                    .compile_transform(ByFileName)
                    .compile_transform(Second),
            )
            .expect("configured before the first start");
        });

        let script = self.write(name, source);
        Engine::execute(
            CliRequest::new()
                .build(script)
                .expect("the request builds"),
        )
        .expect("the engine runs the script")
    }
}

/// Includes `file` and prints what it returned, or what it threw.
const INCLUDE: &str = r#"<?php
function outcome(string $file): string {
    try {
        return (string) include __DIR__ . '/' . $file;
    } catch (Error $error) {
        return $error::class . ': ' . $error->getMessage()
            . ' at ' . basename($error->getFile()) . ':' . $error->getLine();
    }
}
"#;

fn including(files: &[&str]) -> String {
    let mut source = INCLUDE.to_owned();
    for file in files {
        source.push_str(&format!("echo outcome('{file}'), \"\\n\";\n"));
    }
    source
}

#[test]
fn the_script_and_its_includes_compile_from_the_rewritten_source() {
    let scripts = Scripts::new();
    scripts.write(
        "rewrite_included.php",
        "<?php\n\nreturn 'ORIGINAL ' . basename(__FILE__) . ' ' . __LINE__;",
    );

    let result = scripts.run(
        "rewrite_main.php",
        "<?php\necho 'ORIGINAL ', __LINE__, \"\\n\",\n    include __DIR__ . '/rewrite_included.php';",
    );

    assert_eq!(
        result.text(),
        "REWRITTEN BY RUST 2\nREWRITTEN BY RUST rewrite_included.php 3"
    );
}

#[test]
fn each_transform_sees_the_previous_ones_source() {
    let result = Scripts::new()
        .run("rewrite_order.php", "<?php echo 'ORIGINAL TWICE?';");

    assert_eq!(result.text(), "REWRITTEN BY RUST TWICE!");
}

#[test]
fn a_rejected_include_throws_a_compile_error_at_the_named_line() {
    let scripts = Scripts::new();
    scripts.write("reject.php", "<?php\n\neval('1;');\n");
    scripts.write("plain.php", "<?php return 'plain';");

    let result =
        scripts.run("catches.php", &including(&["reject.php", "plain.php"]));

    assert_eq!(
        result.text(),
        "CompileError: by-name: eval is not allowed at reject.php:3\nplain\n"
    );
}

#[test]
fn a_rejection_keeps_its_whole_message_and_names_a_line_that_exists() {
    let scripts = Scripts::new();
    scripts.write("zero_byte.php", "<?php\nreturn 1;");
    scripts.write("line_zero.php", "<?php\nreturn 1;");

    let result = scripts.run(
        "messages.php",
        &including(&["zero_byte.php", "line_zero.php"]),
    );

    assert_eq!(
        result.text(),
        "CompileError: by-name: before\0after at zero_byte.php:2\n\
         CompileError: by-name: nowhere in particular at line_zero.php:1\n"
    );
}

#[test]
fn a_rejected_script_ends_the_request_as_a_fatal_error() {
    let scripts = Scripts::new();

    let result = scripts.run("reject.php", "<?php\n\neval('1;');\n");

    let script = dunce::canonicalize(
        scripts
            .0
            .path()
            .join("reject.php"),
    )
    .expect("the script exists");
    assert_eq!(
        result.text().trim(),
        format!(
            "Fatal error: by-name: eval is not allowed in {} on line 3",
            script.display()
        )
    );
    assert_eq!(result.exit_status(), 255);
}

#[test]
fn a_rewrite_with_another_number_of_lines_is_rejected() {
    let scripts = Scripts::new();
    scripts.write("adds_a_line.php", "<?php\nreturn 1;\n");

    let result = scripts.run("lines.php", &including(&["adds_a_line.php"]));

    assert_eq!(
        result.text(),
        "CompileError: by-name: the transform changed the number of lines from 3 to 4 at adds_a_line.php:1\n"
    );
}

#[test]
fn a_panicking_transform_rejects_only_its_own_file() {
    let scripts = Scripts::new();
    scripts.write("panics.php", "<?php return 1;");
    scripts.write("plain.php", "<?php return 'plain';");

    let result =
        scripts.run("survives.php", &including(&["panics.php", "plain.php"]));

    assert_eq!(
        result.text(),
        "CompileError: by-name: the transform panicked at panics.php:1\nplain\n"
    );
}

#[test]
fn a_rewrite_past_the_memory_limit_ends_only_its_request() {
    let scripts = Scripts::new();
    scripts.write("huge.php", "<?php return 1;");

    let result = scripts.run(
        "limited.php",
        "<?php ini_set('memory_limit', '32M'); include __DIR__ . '/huge.php';",
    );

    assert!(
        result
            .text()
            .contains("Allowed memory size of 33554432 bytes exhausted"),
        "{}",
        result.text()
    );
    assert_eq!(result.exit_status(), 255);
    assert_eq!(
        scripts
            .run("after.php", "<?php echo 'after';")
            .text(),
        "after"
    );
}

#[test]
fn a_parse_error_names_the_transform_that_rewrote_the_file() {
    let scripts = Scripts::new();
    scripts.write("breaks.php", "<?php\nreturn 1;");
    scripts.write("broken.php", "<?php\nreturn 1 +;");

    let result = scripts.run(
        "parse_errors.php",
        &including(&["breaks.php", "broken.php"]),
    );

    assert_eq!(
        result.text(),
        "ParseError: syntax error, unexpected token \";\" (source rewritten by by-name) at breaks.php:2\n\
         ParseError: syntax error, unexpected token \";\" at broken.php:2\n"
    );
}

#[test]
fn a_missing_file_warns_as_php_does() {
    let result = Scripts::new().run(
        "missing.php",
        r#"<?php
set_error_handler(function (int $level, string $message): bool {
    echo str_replace(__DIR__, '', $message), "\n";
    return true;
});
var_dump(include __DIR__ . '/gone.php');
try {
    require __DIR__ . '/gone.php';
} catch (Error $error) {
    echo $error::class, ': ', str_replace(__DIR__, '', $error->getMessage()), "\n";
}
"#,
    );

    let output = result.text();
    let warnings = output
        .lines()
        .filter(|line| line.contains("Failed to open stream"))
        .count();
    assert_eq!(warnings, 2, "one for each statement: {output}");
    assert!(
        output.contains("include(): Failed opening"),
        "PHP's own wording: {output}"
    );
    assert!(
        output.contains("Failed opening required"),
        "PHP's own wording: {output}"
    );
}

#[test]
fn the_scripts_inside_a_phar_are_transformed() {
    let scripts = Scripts::new();

    let built = scripts.run(
        "build.php",
        r#"<?php
foreach (['plain' => null, 'zipped' => Phar::ZIP, 'compressed' => Phar::GZ] as $name => $format) {
    $phar = new Phar(__DIR__ . "/rewrite_$name.phar");
    $phar['rewrite_inner.php'] = "<?php\nreturn 'ORIGINAL inner ' . __LINE__;";
    $phar = match ($format) {
        null => $phar,
        Phar::ZIP => $phar->convertToExecutable(Phar::ZIP, extension: 'zip.phar'),
        Phar::GZ => $phar->compress(Phar::GZ, 'gz.phar'),
    };
    $phar->setStub("<?php\nPhar::mapPhar();\nreturn 'ORIGINAL stub, ' . include 'phar://' . __FILE__ . '/rewrite_inner.php';\n__HALT_COMPILER();");
}
echo 'built';
"#,
    );
    assert_eq!(built.text(), "built");

    let result = scripts.run(
        "phars.php",
        &including(&[
            "rewrite_plain.phar",
            "rewrite_zipped.zip.phar",
            "rewrite_compressed.gz.phar",
        ]),
    );

    assert_eq!(
        result.text(),
        "REWRITTEN BY RUST stub, REWRITTEN BY RUST inner 2\n".repeat(3)
    );
}
