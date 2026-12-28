//! Compile transforms under OPcache, which stores the transformed file: in
//! shared memory, in its file cache, and when it preloads.
//!
//! Its own test binary: the transform and INI are configured before the first
//! `start()`, and PHP boots once per process.

#![cfg(php_linked)]

use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use ripht_php_sapi::{
    CliRequest, CompileTransform, Compiled, Engine, SapiConfig, WebRequest,
};

/// Writes its text over `ORIGINAL`.
struct Stamp {
    text: String,
}

impl Stamp {
    fn new(text: &str) -> Self {
        Self { text: text.into() }
    }
}

static TRANSFORMED: AtomicUsize = AtomicUsize::new(0);

impl CompileTransform for Stamp {
    fn name(&self) -> &str {
        "stamp"
    }

    fn cache_key(&self) -> String {
        self.text.clone()
    }

    fn transform(&self, _path: &Path, source: &[u8]) -> Compiled {
        TRANSFORMED.fetch_add(1, Ordering::Relaxed);

        Compiled::Source(
            String::from_utf8_lossy(source)
                .replace("ORIGINAL", &self.text)
                .into_bytes(),
        )
    }
}

/// Refuses `eval`, and has a bug that `panics.php` sets off.
struct NoEval;

impl CompileTransform for NoEval {
    fn name(&self) -> &str {
        "no-eval"
    }

    fn cache_key(&self) -> String {
        "1".into()
    }

    fn transform(&self, path: &Path, source: &[u8]) -> Compiled {
        if path.ends_with("panics.php") {
            panic!("the transform's own bug");
        }
        if String::from_utf8_lossy(source).contains("eval(") {
            return Compiled::Rejected {
                line: 1,
                message: "eval is not allowed".to_owned(),
            };
        }
        Compiled::Unchanged
    }
}

fn opcache() -> SapiConfig {
    SapiConfig::new()
        .ignore_php_ini(true)
        .ini_entry("opcache.enable", "1")
        .ini_entry("opcache.enable_cli", "1")
        .ini_entry("opcache.file_update_protection", "0")
}

#[test]
fn a_cached_file_runs_transformed_without_another_transform() {
    let scripts = tempfile::tempdir().expect("a directory for the scripts");
    let script = scripts
        .path()
        .join("index.php");
    let preload = scripts
        .path()
        .join("preload.php");
    std::fs::write(
        &script,
        "<?php\necho include __DIR__ . '/included.php', include __DIR__ . '/included.php';\n\
         echo function_exists('preloaded') ? preloaded() : '';",
    )
    .expect("the script is written");
    std::fs::write(
        scripts
            .path()
            .join("included.php"),
        "<?php\n\nreturn 'ORIGINAL ' . __LINE__ . ', ';",
    )
    .expect("the included file is written");
    std::fs::write(
        &preload,
        "<?php\nfunction preloaded() {\n    return 'ORIGINAL ' . __LINE__;\n}",
    )
    .expect("the preload script is written");

    let mut config = opcache().compile_transform(Stamp::new("stamped"));
    // OPcache refuses to preload on Windows.
    if cfg!(unix) {
        config = config.ini_entry("opcache.preload", preload.to_string_lossy());
    }
    Engine::configure(config).expect("configured before the first start");
    Engine::start().expect("the engine starts");
    let preloaded = if cfg!(unix) { "stamped 3" } else { "" };
    assert_eq!(
        TRANSFORMED.swap(0, Ordering::Relaxed),
        usize::from(cfg!(unix)),
        "the preload script"
    );

    for transformed in [2, 0] {
        let result = Engine::execute(
            WebRequest::get()
                .build(&script)
                .expect("the request builds"),
        )
        .expect("the script runs");

        assert_eq!(result.text(), format!("stamped 3, stamped 3, {preloaded}"));
        assert_eq!(TRANSFORMED.swap(0, Ordering::Relaxed), transformed);
    }
}

/// Set for the process a test runs again in, since PHP starts once per process.
const DIRECTORY: &str = "RIPHT_TEST_DIRECTORY";
const STAMPS: &str = "RIPHT_TEST_STAMPS";

fn run_again(test: &str, directory: &Path, stamps: &str) {
    let status =
        Command::new(std::env::current_exe().expect("this test's executable"))
            .args(["--exact", test, "--nocapture"])
            .env(DIRECTORY, directory)
            .env(STAMPS, stamps)
            .status()
            .expect("the process starts");
    assert!(status.success(), "{stamps}: {status}");
}

#[test]
fn a_refused_file_is_not_cached() {
    let Ok(directory) = std::env::var(DIRECTORY) else {
        let directory = tempfile::tempdir().expect("a directory");
        run_again("a_refused_file_is_not_cached", directory.path(), "");
        return;
    };
    let write = |name: &str, source: &str| {
        let path = Path::new(&directory).join(name);
        std::fs::write(&path, source).expect("the file is written");
        path
    };
    let script = write(
        "index.php",
        "<?php
foreach (['eval.php', 'panics.php', 'eval.php'] as $file) {
    try {
        echo include __DIR__ . '/' . $file, \"\\n\";
    } catch (CompileError $error) {
        echo $error->getMessage(), \"\\n\";
    }
}",
    );
    write("eval.php", "<?php return eval('return 1;');");
    write("panics.php", "<?php return 2;");
    Engine::configure(opcache().compile_transform(NoEval))
        .expect("configured before the first start");
    let run = || {
        Engine::execute(
            WebRequest::get()
                .build(&script)
                .expect("the request builds"),
        )
        .expect("the script runs")
        .text()
    };

    let refused = "no-eval: eval is not allowed\n\
         no-eval: the transform panicked\n\
         no-eval: eval is not allowed\n";
    assert_eq!(run(), refused);
    assert_eq!(run(), refused);

    write("eval.php", "<?php return 1;");
    assert_eq!(run(), "1\nno-eval: the transform panicked\n1\n");
}

#[test]
fn the_file_cache_keeps_the_output_of_other_transforms_apart() {
    if let Ok(directory) = std::env::var(DIRECTORY) {
        let stamps = std::env::var(STAMPS).expect("the stamps");
        run_from_the_file_cache(Path::new(&directory), &stamps);
        return;
    }

    let directory = tempfile::tempdir().expect("a directory for the cache");
    std::fs::create_dir(directory.path().join("cache"))
        .expect("the file cache's directory");
    std::fs::write(
        directory
            .path()
            .join("index.php"),
        "<?php echo 'ORIGINAL';",
    )
    .expect("the script is written");
    let run = |stamps: &str| {
        run_again(
            "the_file_cache_keeps_the_output_of_other_transforms_apart",
            directory.path(),
            stamps,
        );
        std::fs::read_to_string(
            directory
                .path()
                .join("output"),
        )
        .expect("the process wrote its output")
    };

    assert_eq!(run("hello"), "hello, 1 transformed");
    assert_eq!(run("hello"), "hello, 0 transformed");
    assert_eq!(run("bye"), "bye, 1 transformed");
    assert_eq!(run("hello,bye"), "hello, 2 transformed");
    assert_eq!(run("bye,hello"), "bye, 2 transformed", "in the other order");
}

/// One process's request for the script, against the shared file cache.
fn run_from_the_file_cache(directory: &Path, stamps: &str) {
    let config = opcache()
        .ini_entry("opcache.file_cache_only", "1")
        .ini_entry(
            "opcache.file_cache",
            // A Windows temporary path can hold `~`, an operator in php.ini.
            format!("{:?}", directory.join("cache")),
        );
    Engine::configure(
        stamps
            .split(',')
            .map(Stamp::new)
            .fold(config, SapiConfig::compile_transform),
    )
    .expect("configured before the first start");
    let result = Engine::execute(
        CliRequest::new()
            .build(directory.join("index.php"))
            .expect("the request builds"),
    )
    .expect("the script runs");

    std::fs::write(
        directory.join("output"),
        format!(
            "{}, {} transformed",
            result.text(),
            TRANSFORMED.load(Ordering::Relaxed)
        ),
    )
    .expect("the output is written");
}
