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

/// Writes its own version over `ORIGINAL`.
struct Stamp {
    version: u32,
}

static TRANSFORMED: AtomicUsize = AtomicUsize::new(0);

impl CompileTransform for Stamp {
    fn name(&self) -> &str {
        "stamp"
    }

    fn version(&self) -> u32 {
        self.version
    }

    fn transform(&self, _path: &Path, source: &[u8]) -> Compiled {
        TRANSFORMED.fetch_add(1, Ordering::Relaxed);

        Compiled::Source(
            String::from_utf8_lossy(source)
                .replace("ORIGINAL", &format!("version {}", self.version))
                .into_bytes(),
        )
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

    let mut config = opcache().compile_transform(Stamp { version: 1 });
    // OPcache refuses to preload on Windows.
    if cfg!(unix) {
        config = config.ini_entry("opcache.preload", preload.to_string_lossy());
    }
    Engine::configure(config).expect("configured before the first start");
    Engine::start().expect("the engine starts");
    let preloaded = if cfg!(unix) { "version 1 3" } else { "" };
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

        assert_eq!(
            result.text(),
            format!("version 1 3, version 1 3, {preloaded}")
        );
        assert_eq!(TRANSFORMED.swap(0, Ordering::Relaxed), transformed);
    }
}

const VERSION: &str = "RIPHT_TEST_TRANSFORM_VERSION";
const DIRECTORY: &str = "RIPHT_TEST_FILE_CACHE_DIRECTORY";

#[test]
fn the_file_cache_keeps_each_versions_output_apart() {
    if let Ok(version) = std::env::var(VERSION) {
        run_from_the_file_cache(
            version
                .parse()
                .expect("a version"),
        );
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
    let run = |version: u32| {
        let status = Command::new(
            std::env::current_exe().expect("this test's executable"),
        )
        .args(["--exact", "the_file_cache_keeps_each_versions_output_apart"])
        .env(VERSION, version.to_string())
        .env(DIRECTORY, directory.path())
        .status()
        .expect("the process starts");
        assert!(status.success(), "version {version}: {status}");

        std::fs::read_to_string(
            directory
                .path()
                .join("output"),
        )
        .expect("the process wrote its output")
    };

    assert_eq!(run(1), "version 1, 1 transformed");
    assert_eq!(run(1), "version 1, 0 transformed");
    assert_eq!(run(2), "version 2, 1 transformed");
}

/// One process's request for the script, against the shared file cache.
fn run_from_the_file_cache(version: u32) {
    let directory = std::env::var(DIRECTORY).expect("the cache's directory");
    let directory = Path::new(&directory);

    Engine::configure(
        opcache()
            .ini_entry("opcache.file_cache_only", "1")
            .ini_entry(
                "opcache.file_cache",
                directory
                    .join("cache")
                    .to_string_lossy(),
            )
            .compile_transform(Stamp { version }),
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
