//! Generated and staged plans must resolve to the same linker inputs.
//!
//! Each producer must supply the complete platform inputs before hashing its
//! plan, then this compares directive for directive. No PHP boot is involved —
//! it reads `bin/php-config`, the staged plan, and `lib/`.
//!
//! The two real generation checks run only on macOS, the sole target allowed
//! to derive plans from `php-config`. The target-refusal check runs everywhere
//! because it answers before reading a prefix.

use std::path::Path;

#[cfg(target_os = "macos")]
use std::path::PathBuf;

use ripht_runtime_manifest::{
    LINK_PLAN, LINK_PLAN_SCHEMA_VERSION, WINDOWS_REQUIRED_LINK_DIRECTIVES, cargo_plan_from_bytes,
    generate_link_plan, generate_windows_link_plan,
};

#[cfg(target_os = "macos")]
use ripht_runtime_manifest::{PHP_CONFIG, query_libs};

/// The prefix's `php-config --libs`, captured as the build does.
#[cfg(target_os = "macos")]
fn php_config_libs(prefix: &Path) -> String {
    query_libs(&prefix.join(PHP_CONFIG)).expect("php-config --libs")
}

/// The prefix the crate was built against.
#[cfg(target_os = "macos")]
fn prefix() -> Option<PathBuf> {
    std::env::var_os("RIPHT_PHP_SAPI_PREFIX").map(PathBuf::from)
}

/// The canonical plan staged in `prefix`.
///
/// Returns `None` for a prefix that stages nothing. That is valid only for the
/// macOS derivation path; the comparison simply has nothing to do.
#[cfg(target_os = "macos")]
fn staged_plan(prefix: &Path) -> Option<PathBuf> {
    let plan = prefix.join("lib").join(LINK_PLAN);
    plan.is_file().then_some(plan)
}

#[cfg(target_os = "macos")]
fn directives_of(prefix: &Path, bytes: &[u8], label: &str) -> Vec<String> {
    cargo_plan_from_bytes(
        std::env::consts::OS,
        std::env::consts::ARCH,
        "",
        prefix,
        bytes,
        label,
    )
    .unwrap_or_else(|error| {
        panic!(
            "{label} failed the contract: {error}; plan: {}",
            String::from_utf8_lossy(bytes)
        )
    })
    .directives
}

/// Effective directive for effective directive, in order.
///
/// Order matters and is asserted, not sorted away: linkers resolve archives
/// left to right, so a plan with the right set in the wrong sequence can fail
/// to link while looking correct in a diff.
#[test]
#[cfg(target_os = "macos")]
fn the_generated_plan_matches_the_shipped_one() {
    let Some(prefix) = prefix() else {
        eprintln!("SKIP: RIPHT_PHP_SAPI_PREFIX is unset");
        return;
    };
    let Some(plan) = staged_plan(&prefix) else {
        eprintln!("SKIP: the configured prefix stages no link plan to compare against");
        return;
    };

    let generated = generate_link_plan(
        std::env::consts::OS,
        std::env::consts::ARCH,
        "",
        &prefix,
        &php_config_libs(&prefix),
    )
    .expect("generation failed against the configured prefix");

    let mine = directives_of(&prefix, &generated, "generated plan");
    let staged = std::fs::read(&plan).expect("read the staged plan");
    let theirs = directives_of(&prefix, &staged, "staged plan");

    assert_eq!(
        mine.len(),
        theirs.len(),
        "generated {} directives against the shipped plan's {}",
        mine.len(),
        theirs.len()
    );
    for (index, (a, b)) in mine.iter().zip(&theirs).enumerate() {
        assert_eq!(a, b, "directive {index} diverges");
    }
}

/// And it survives the contract it will actually be validated by.
///
/// Matching the shipped plan is necessary but not sufficient: the generated
/// bytes still have to pass schema, target, archive-digest and path-safety
/// checks, which is what the build script puts them through.
#[test]
#[cfg(target_os = "macos")]
fn the_generated_plan_passes_the_contract() {
    let Some(prefix) = prefix() else {
        eprintln!("SKIP: RIPHT_PHP_SAPI_PREFIX is unset");
        return;
    };

    let generated = generate_link_plan(
        std::env::consts::OS,
        std::env::consts::ARCH,
        "",
        &prefix,
        &php_config_libs(&prefix),
    )
    .expect("generation failed");

    let resolved = cargo_plan_from_bytes(
        std::env::consts::OS,
        std::env::consts::ARCH,
        "",
        &prefix,
        &generated,
        "generated plan",
    )
    .expect("the generated plan failed the contract it must satisfy");

    assert!(
        !resolved.directives.is_empty(),
        "the contract resolved no directives"
    );
    assert!(
        resolved
            .archives
            .iter()
            .any(|archive| archive == "lib/libphp.a"),
        "libphp.a is missing from the archive set"
    );
}

/// A target whose rules were never verified is refused, not guessed at.
///
/// Runs everywhere: the target is checked before the prefix is read, so this
/// needs no PHP build to answer.
#[test]
fn an_unverified_target_is_refused() {
    let error = generate_link_plan("linux", "x86_64", "musl", Path::new("/nonexistent"), "")
        .expect_err("a non-macOS target must be refused");
    let message = error.to_string();

    assert!(
        message.contains("macOS only") && message.contains("linux"),
        "the refusal should name the limit and the target: {message}"
    );
}

/// `spc spc-config --libs` for a Windows embed build, as the CI job captures it.
const WINDOWS_SPC_LIBS: &str = r#"/LIBPATH:"D:\a\x\buildroot\lib" php8embed.lib libssl.lib libcrypto.lib zlib_a.lib kernel32.lib ole32.lib user32.lib advapi32.lib shell32.lib ws2_32.lib dnsapi.lib psapi.lib bcrypt.lib"#;

const WINDOWS_PREFIX_LIBRARIES: [&str; 4] =
    ["php8embed.lib", "libssl.lib", "libcrypto.lib", "zlib_a.lib"];

/// A Windows prefix holding `libraries`, removed when the returned directory
/// drops.
fn windows_prefix(name: &str, libraries: &[&str]) -> (tempfile::TempDir, std::path::PathBuf) {
    let root = tempfile::Builder::new()
        .prefix(&format!("ripht-link-plan-gen-windows-{name}-"))
        .tempdir()
        .expect("prefix directory");
    let prefix = root.path().to_path_buf();
    std::fs::create_dir_all(prefix.join("lib")).expect("lib");
    for library in libraries {
        std::fs::write(prefix.join("lib").join(library), library.as_bytes()).expect("library");
    }
    std::fs::write(prefix.join("lib/README.txt"), b"not an archive").expect("unrelated file");
    (root, prefix)
}

fn plan_json(bytes: &[u8]) -> serde_json::Value {
    serde_json::from_slice(bytes).expect("generated plan is JSON")
}

#[test]
fn windows_generation_maps_spc_config_libs_onto_a_valid_plan() {
    let (_prefix_dir, prefix) = windows_prefix("maps", &WINDOWS_PREFIX_LIBRARIES);

    let bytes = generate_windows_link_plan("x86_64", "msvc", &prefix, WINDOWS_SPC_LIBS)
        .expect("generation succeeds over the fixture");
    let plan = plan_json(&bytes);

    assert_eq!(plan["schema_version"], LINK_PLAN_SCHEMA_VERSION);
    assert_eq!(
        plan["target"],
        serde_json::json!({"os": "windows", "arch": "x86_64", "env": "msvc"})
    );
    let mut expected = vec![
        "rustc-link-search=native={prefix}/lib".to_string(),
        "rustc-link-arg={prefix}/lib/php8embed.lib".to_string(),
        "rustc-link-arg={prefix}/lib/libssl.lib".to_string(),
        "rustc-link-arg={prefix}/lib/libcrypto.lib".to_string(),
        "rustc-link-arg={prefix}/lib/zlib_a.lib".to_string(),
    ];
    expected.extend(
        [
            "kernel32", "ole32", "user32", "advapi32", "shell32", "ws2_32", "dnsapi", "psapi",
            "bcrypt", "pathcch", "secur32", "crypt32", "gdi32", "userenv", "mswsock",
        ]
        .map(|library| format!("rustc-link-lib=dylib={library}")),
    );
    assert_eq!(
        plan["directives"],
        serde_json::to_value(&expected).expect("directives")
    );
    let archives = plan["archives"]
        .as_array()
        .expect("archives")
        .iter()
        .map(|archive| archive["path"].as_str().expect("path").to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        archives,
        [
            "lib/libcrypto.lib",
            "lib/libssl.lib",
            "lib/php8embed.lib",
            "lib/zlib_a.lib"
        ]
    );

    let resolved = cargo_plan_from_bytes(
        "windows",
        "x86_64",
        "msvc",
        &prefix,
        &bytes,
        "generated plan",
    )
    .expect("the generated plan satisfies the contract");
    for library in ["php8embed", "libssl", "libcrypto", "zlib_a"] {
        let directive = format!("rustc-link-lib=static:-bundle={library}");
        assert!(
            resolved.directives.contains(&directive),
            "missing {directive}"
        );
    }
    for required in WINDOWS_REQUIRED_LINK_DIRECTIVES {
        assert!(
            resolved
                .directives
                .iter()
                .any(|directive| directive == required)
        );
    }
}

#[test]
fn windows_generation_stages_the_static_library_over_an_import_stub() {
    let (_prefix_dir, prefix) =
        windows_prefix("import-stub", &["php8embed.lib", "zstd.lib", "zstd_a.lib"]);

    let bytes = generate_windows_link_plan("x86_64", "msvc", &prefix, "php8embed.lib zstd.lib")
        .expect("generation");
    let directives = plan_json(&bytes)["directives"].clone();
    let directives = directives.as_array().expect("directives");

    assert!(directives.contains(&serde_json::json!("rustc-link-arg={prefix}/lib/zstd_a.lib")));
    assert!(!directives.contains(&serde_json::json!("rustc-link-arg={prefix}/lib/zstd.lib")));
    assert!(
        cargo_plan_from_bytes(
            "windows",
            "x86_64",
            "msvc",
            &prefix,
            &bytes,
            "generated plan"
        )
        .is_ok()
    );
}

#[test]
fn windows_generation_skips_quoted_library_paths() {
    let (_prefix_dir, prefix) = windows_prefix("quoted", &["php8embed.lib"]);

    let bytes = generate_windows_link_plan(
        "x86_64",
        "msvc",
        &prefix,
        r#"/LIBPATH:"C:\Program Files\x\lib" php8embed.lib"#,
    )
    .expect("a quoted path with spaces is one token");
    assert!(
        cargo_plan_from_bytes(
            "windows",
            "x86_64",
            "msvc",
            &prefix,
            &bytes,
            "generated plan"
        )
        .is_ok()
    );
}

#[test]
fn windows_generation_refuses_what_it_cannot_map() {
    let (_prefix_dir, prefix) = windows_prefix("refusals", &WINDOWS_PREFIX_LIBRARIES);

    for token in [
        "-lssl",
        "/NODEFAULTLIB:libcmt",
        "C:\\x\\foo.lib",
        "libfoo.a",
    ] {
        let error = generate_windows_link_plan(
            "x86_64",
            "msvc",
            &prefix,
            &format!("php8embed.lib {token}"),
        )
        .expect_err("an unmapped token is refused");
        assert_eq!(
            error.to_string(),
            format!(
                "spc spc-config --libs names '{token}', which Ripht can't link. Rebuild the prefix with this Ripht"
            )
        );
    }

    let error = generate_windows_link_plan("x86_64", "msvc", &prefix, "  ")
        .expect_err("an empty list is refused");
    assert!(
        error
            .to_string()
            .starts_with("spc spc-config --libs names no libraries"),
        "{error}"
    );
    let error = generate_windows_link_plan("x86_64", "msvc", &prefix, "libssl.lib kernel32.lib")
        .expect_err("a list without the embed library is refused");
    assert!(error.to_string().contains("php8embed.lib"), "{error}");
    let error = generate_windows_link_plan("x86_64", "gnu", &prefix, WINDOWS_SPC_LIBS)
        .expect_err("windows-gnu is refused");
    assert!(error.to_string().contains("msvc"), "{error}");
    assert!(!prefix.join("lib").join(LINK_PLAN).exists());
}
