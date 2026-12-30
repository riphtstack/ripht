#[cfg(unix)]
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use tempfile::TempDir;

use ripht_runtime_manifest::cargo_selection::{
    CargoPrefixOrigin, PROJECT_ENV, STORE_ENV, managed_php_prefix, prefix_diagnostic,
};
use ripht_runtime_manifest::{
    LINK_OWNER_ENV, LINK_PLAN, LINK_PLAN_SCHEMA_VERSION, LINUX_REQUIRED_LINK_DIRECTIVES,
    LinkPlanInput, LinkPlanOutput, LinkPlanSchema, MACOS_REQUIRED_LINK_DIRECTIVES, PHP_VERSION_ENV,
    PHP_VERSION_SELECTORS, PhpConfigQueryError, PhpRelease, PhpVersionSelectionError,
    PrefixCandidates, PrefixReleaseError, PrefixSelectionError, PrefixValidationError,
    REQUIRED_PHP_HEADERS, StaticPhpLinkOwner, cargo_plan_from_bytes,
    complete_generated_platform_directives, ensure_php_prefix, ensure_php_release,
    fallback_prefixes, inspect_link_plan, libphp_contains_cli_sapi, link_plan_input,
    link_plan_schema, php_version_id, prefix_candidates, query_libs, sapi_shim_defines,
    select_php_prefix,
};
#[cfg(unix)]
use ripht_runtime_manifest::{
    LinkPlanGenerateError, PHP_CONFIG, archive_name, generate_link_plan as generate, is_docs_rs,
};
use ripht_runtime_manifest::{
    WINDOWS_EMBED_LIBRARY, WINDOWS_REQUIRED_LINK_DIRECTIVES, WINDOWS_REQUIRED_PHP_HEADERS,
    ensure_windows_crt_static, propagating_directive_for_target,
};

/// A query for targets that never derive a plan; calling it fails the test.
fn never_queried(path: &Path) -> Result<String, PhpConfigQueryError> {
    panic!(
        "{} was queried for a target that stages its plan",
        path.display()
    )
}

/// The fixture's `php-config --libs`, captured as the build does.
#[cfg(unix)]
fn php_config_libs(prefix: &Path) -> String {
    query_libs(&prefix.join(PHP_CONFIG)).expect("php-config --libs")
}

/// The Cargo directives and archives of the staged plan at `path`.
fn cargo_plan(
    target_os: &str,
    target_arch: &str,
    target_env: &str,
    prefix: &Path,
    path: &Path,
) -> Result<LinkPlanOutput, String> {
    let bytes = fs::read(path).expect("plan bytes");

    cargo_plan_from_bytes(
        target_os,
        target_arch,
        target_env,
        prefix,
        &bytes,
        "staged plan",
    )
}

/// Fallback candidates searched without a `RIPHT_PHP_VERSION`.
fn any_branch(prefixes: Vec<PathBuf>) -> PrefixCandidates {
    PrefixCandidates::Fallbacks {
        version: None,
        prefixes,
    }
}

#[test]
fn cargo_recovery_uses_the_rejected_php_branch_when_known() {
    let directory = TempDir::new().unwrap();
    let prefix = directory.path();
    let include = prefix.join("include/php");
    for header in REQUIRED_PHP_HEADERS {
        let file = include.join(header);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, "").unwrap();
    }
    fs::write(
        include.join("main/php_version.h"),
        "#define PHP_VERSION \"8.6.0\"\n",
    )
    .unwrap();
    let error = PrefixSelectionError::ExplicitInvalid {
        prefix: prefix.to_path_buf(),
        cause: PrefixValidationError::MissingStaticLibrary,
    };
    let managed = prefix_diagnostic(&error, CargoPrefixOrigin::Managed, "linux", None);
    assert!(managed.contains("`ripht use 8.6`"));
    assert!(!managed.contains("Update Ripht"));

    let error = PrefixSelectionError::NoUsableFallback { rejected: vec![] };
    let fallback = prefix_diagnostic(&error, CargoPrefixOrigin::Fallback, "linux", None);
    assert!(fallback.contains("`ripht use <version> --global`"));
}

#[test]
fn a_php_below_its_security_floor_asks_for_a_newer_ripht_first() {
    let prefix = PathBuf::from("php");
    let cause = || {
        PrefixValidationError::PhpRelease(PrefixReleaseError::Release(
            ensure_php_release("8.5.0").unwrap_err(),
        ))
    };
    let errors = [
        PrefixSelectionError::ExplicitInvalid {
            prefix: prefix.clone(),
            cause: cause(),
        },
        PrefixSelectionError::SelectedInvalid {
            version: "8.5",
            prefix,
            cause: cause(),
        },
    ];

    for (error, target_os) in errors.iter().zip(["macos", "windows"]) {
        let message = prefix_diagnostic(error, CargoPrefixOrigin::Managed, target_os, Some("8.5"));
        assert!(
            message.ends_with(
                "Update Ripht, then run `ripht use 8.5` in this project: each Ripht release installs its own PHP builds."
            ),
            "{message}"
        );
    }
}

#[test]
fn link_plan_resolves_only_the_declared_final_prefix() {
    let (_prefix_dir, prefix) = prefix("valid");
    let plan = write_plan(&prefix, "macos", "aarch64", None);

    let plan = cargo_plan("macos", "aarch64", "", &prefix, &plan).expect("plan");
    assert_eq!(plan.archives, vec![PathBuf::from("lib/libphp.a")]);
    let directives = plan.directives;

    assert!(
        directives
            .iter()
            .any(|directive| directive == "rustc-link-lib=static:-bundle=php")
    );
    assert!(
        !directives
            .iter()
            .any(|directive| directive.starts_with("rustc-link-arg=") && directive.ends_with(".a"))
    );
}

#[test]
fn static_php_link_owner_selects_exactly_one_emitter() {
    assert_eq!(LINK_OWNER_ENV, "RIPHT_PHP_SAPI_LINK_OWNER");

    let (_prefix_dir, prefix) = prefix("link-owner");
    let plan_path = write_plan(&prefix, "macos", "aarch64", None);
    let plan = cargo_plan("macos", "aarch64", "", &prefix, &plan_path).expect("plan");

    for unset_or_ripht in [None, Some("ripht")] {
        let ripht = StaticPhpLinkOwner::from_env_value(unset_or_ripht).expect("ripht");
        assert_eq!(ripht.metadata_value(), "ripht");
        assert_eq!(ripht.directives(&plan), plan.directives);
    }
    for refused in ["", "Consumer", "1"] {
        let error = StaticPhpLinkOwner::from_env_value(Some(refused)).expect_err(refused);
        assert!(error.contains(LINK_OWNER_ENV), "{error}");
    }

    let consumer = StaticPhpLinkOwner::from_env_value(Some("consumer")).expect("consumer");
    assert_eq!(consumer.metadata_value(), "consumer");
    assert!(consumer.directives(&plan).is_empty());
    assert_eq!(plan.archives, vec![PathBuf::from("lib/libphp.a")]);
}

#[test]
fn linux_sapi_shim_enables_gnu_header_declarations() {
    assert_eq!(sapi_shim_defines("linux"), &["_GNU_SOURCE"]);
    assert!(sapi_shim_defines("macos").is_empty());
}

#[test]
fn macos_link_plan_refuses_missing_platform_link_inputs() {
    let (_prefix_dir, prefix) = prefix("missing-macos-platform-inputs");

    for missing in MACOS_REQUIRED_LINK_DIRECTIVES {
        let plan = write_incomplete_macos_plan(&prefix, missing);
        let error = match cargo_plan("macos", "aarch64", "", &prefix, &plan) {
            Ok(_) => panic!("an incomplete macOS plan must be refused"),
            Err(error) => error,
        };

        assert!(
            error.contains(missing),
            "the refusal should name {missing}: {error}"
        );
    }
}

#[test]
fn generated_macos_platform_floor_is_exactly_once() {
    let mut directives = vec![
        "rustc-link-lib=framework=CoreFoundation".to_string(),
        "rustc-link-lib=dylib=z".to_string(),
        "rustc-link-lib=framework=CoreFoundation".to_string(),
    ];

    complete_generated_platform_directives("macos", &mut directives);

    for required in MACOS_REQUIRED_LINK_DIRECTIVES {
        assert_eq!(
            directives
                .iter()
                .filter(|directive| directive.as_str() == required)
                .count(),
            1,
            "generated plans must carry {required} exactly once"
        );
    }
}

#[test]
fn platform_validation_requires_the_target_floor() {
    let (_prefix_dir, prefix) = prefix("non-macos-platform-inputs");
    let plan = write_plan(&prefix, "linux", "x86_64", None);
    let output = match cargo_plan("linux", "x86_64", "musl", &prefix, &plan) {
        Ok(output) => output,
        Err(error) => panic!("Linux plan failed: {error}"),
    };

    for macos_only in MACOS_REQUIRED_LINK_DIRECTIVES {
        assert!(!output.directives.iter().any(|value| value == macos_only));
    }
    assert!(
        output
            .directives
            .iter()
            .any(|directive| directive == "rustc-link-lib=static:+whole-archive,-bundle=php")
    );
    assert!(
        output
            .directives
            .iter()
            .any(|directive| directive == "rustc-link-lib=dylib=stdc++")
    );
    assert!(
        !output
            .directives
            .iter()
            .any(|directive| directive == "rustc-link-arg=-lstdc++")
    );
}

#[test]
fn linux_library_flags_become_propagating_link_libs() {
    for (directive, expected) in [
        ("rustc-link-arg=-lstdc++", "rustc-link-lib=dylib=stdc++"),
        ("rustc-link-arg=-pthread", "rustc-link-lib=dylib=pthread"),
    ] {
        assert_eq!(
            propagating_directive_for_target("linux", directive.to_string()).expect(directive),
            expected
        );
    }
}

#[test]
fn linux_archive_groups_are_refused() {
    for directive in [
        "rustc-link-arg=-Wl,--start-group",
        "rustc-link-arg=-Wl,--end-group",
    ] {
        let error =
            propagating_directive_for_target("linux", directive.to_string()).expect_err(directive);
        assert!(error.contains("archive group marker"), "{error}");
    }
}

#[test]
fn archive_linker_args_become_propagating_link_libs() {
    assert_eq!(
        propagating_directive_for_target(
            "macos",
            "rustc-link-arg=-Wl,-force_load,/opt/php/lib/libphp.a".to_string()
        )
        .expect("force_load"),
        "rustc-link-lib=static:+whole-archive,-bundle=php"
    );
    assert_eq!(
        propagating_directive_for_target(
            "macos",
            "rustc-link-arg=/opt/php/lib/libclang_rt.osx.a".to_string()
        )
        .expect("plain archive"),
        "rustc-link-lib=static:-bundle=clang_rt.osx"
    );
    assert_eq!(
        propagating_directive_for_target(
            "macos",
            "rustc-link-arg=-Wl,--whole-archive,/opt/php/lib/libphp.a,--no-whole-archive"
                .to_string()
        )
        .expect("gnu whole-archive"),
        "rustc-link-lib=static:+whole-archive,-bundle=php"
    );
}

#[test]
fn non_archive_directives_pass_through_unchanged() {
    for directive in [
        "rustc-link-arg=-pthread",
        "rustc-link-lib=dylib=c++",
        "rustc-link-search=native=/opt/php/lib",
        "rustc-link-arg=/opt/php/lib/notanarchive.txt",
    ] {
        assert_eq!(
            propagating_directive_for_target("macos", directive.to_string()).expect("pass-through"),
            directive
        );
    }
}

#[test]
fn unrecognized_archive_linker_args_are_rejected() {
    for directive in [
        "rustc-link-arg=-Wl,--whole-archive",
        "rustc-link-arg=-Wl,--whole-archive,/opt/php/lib/libphp.a",
        "rustc-link-arg=-Wl,--whole-archive,/opt/php/lib/libphp.a,--no-whole-archive,extra",
        "rustc-link-arg=-Wl,/opt/php/lib/extra.a",
    ] {
        let argument = directive.trim_start_matches("rustc-link-arg=");
        assert_eq!(
            propagating_directive_for_target("macos", directive.to_string()),
            Err(format!(
                "unsupported archive-bearing linker argument: {argument}"
            ))
        );
    }
}

#[test]
fn link_plan_rejects_target_identity_mismatch() {
    let (_prefix_dir, prefix) = prefix("mismatch");
    let plan = write_plan(&prefix, "linux", "x86_64", None);

    let error = cargo_plan("macos", "aarch64", "", &prefix, &plan).unwrap_err();
    assert_eq!(
        error,
        "link plan targets linux/x86_64/musl but Cargo targets macos/aarch64/"
    );
}

#[cfg(unix)]
#[test]
fn link_plan_rejects_symlinked_archives() {
    let (_prefix_dir, prefix) = prefix("symlink");
    let outside = prefix.parent().expect("parent").join("outside.a");
    fs::write(&outside, b"outside").expect("outside");
    fs::remove_file(prefix.join("lib/libphp.a")).expect("remove archive");
    std::os::unix::fs::symlink(&outside, prefix.join("lib/libphp.a")).expect("symlink");
    let plan = write_plan(&prefix, "macos", "aarch64", None);

    let error = cargo_plan("macos", "aarch64", "", &prefix, &plan).unwrap_err();
    assert_eq!(
        error,
        "link plan archive lib/libphp.a is invalid or unavailable"
    );
    let _ = fs::remove_file(outside);
}

#[test]
fn link_plan_rejects_tampered_directive_identity() {
    let (_prefix_dir, prefix) = prefix("identity");
    let plan = write_plan(&prefix, "macos", "aarch64", Some("0".repeat(64)));

    let error = cargo_plan("macos", "aarch64", "", &prefix, &plan).unwrap_err();
    assert_eq!(
        error,
        "link plan has invalid directive or platform identity"
    );
}

#[test]
fn link_plan_rejects_tampered_final_prefix_archive() {
    let (_prefix_dir, prefix) = prefix("archive-identity");
    let plan = write_plan(&prefix, "macos", "aarch64", None);
    fs::write(prefix.join("lib/libphp.a"), b"tampered").expect("tamper archive");

    let error = cargo_plan("macos", "aarch64", "", &prefix, &plan).unwrap_err();
    assert_eq!(
        error,
        "link plan archive lib/libphp.a is invalid or unavailable"
    );
}

#[test]
fn link_plan_rejects_host_linker_paths() {
    let (_prefix_dir, prefix) = prefix("host-path");
    let plan = write_directive_plan(&prefix, "rustc-link-arg=/private/toolchain/libphp.a");

    let error = cargo_plan("macos", "aarch64", "", &prefix, &plan).unwrap_err();
    assert_eq!(error, "link plan contains a host filesystem path");
}

#[test]
fn link_plan_rejects_undeclared_or_escaped_prefix_archives() {
    let (_prefix_dir, prefix) = prefix("archive-operands");

    for (directive, refusal) in [
        (
            "rustc-link-arg={prefix}/lib/unlisted.a",
            "link plan references an undeclared static archive",
        ),
        (
            "rustc-link-arg={prefix}escape/lib/libphp.a",
            "link plan contains a host filesystem path",
        ),
        (
            "rustc-link-arg=-lunlisted",
            "link plan contains a host filesystem path",
        ),
        (
            "rustc-link-lib=static=unlisted",
            "link plan contains a host filesystem path",
        ),
        (
            "rustc-link-lib=unlisted",
            "link plan contains a host filesystem path",
        ),
    ] {
        let plan = write_directive_plan(&prefix, directive);
        let error = cargo_plan("macos", "aarch64", "", &prefix, &plan).expect_err(directive);
        assert_eq!(error, refusal, "{directive}");
    }
}

/// Rewrites a staged plan as an older Ripht wrote it: under schema 5, with the
/// coroutine-context source field that schema carried.
fn write_older_plan(prefix: &Path) -> PathBuf {
    let path = write_source_plan(
        prefix,
        serde_json::json!({
            "php_version": "8.5.14",
            "php_tarball": "php-8.5.14.tar.xz",
            "php_tarball_hash": "2e30a7fe5679de1acb776915247bc4bfdf79ef0b",
            "patched_files_sha256": hash(b"patched sources"),
            "swoole_coroutine_context": "boost asm",
        }),
    );
    set_plan_schema(&path, 5);
    path
}

fn set_plan_schema(path: &Path, schema: u32) {
    let mut plan: serde_json::Value =
        serde_json::from_slice(&fs::read(path).expect("plan bytes")).expect("plan json");
    plan["schema_version"] = schema.into();
    fs::write(path, serde_json::to_vec(&plan).expect("json")).expect("plan");
}

#[test]
fn an_older_plan_is_named_by_its_schema_before_its_fields() {
    let (_prefix_dir, prefix) = prefix("older-schema");
    let plan = write_older_plan(&prefix);

    assert_eq!(
        link_plan_schema(&fs::read(&plan).expect("plan bytes")),
        Ok(LinkPlanSchema::Older(5))
    );
    let error = cargo_plan("macos", "aarch64", "", &prefix, &plan).expect_err("schema 5 plan");
    assert!(error.contains("RIPHT_LINK_PLAN_OUTDATED"), "{error}");
    assert!(!error.contains("unknown field"), "{error}");
}

#[test]
fn a_newer_plan_is_named_as_newer() {
    let (_prefix_dir, prefix) = prefix("newer-schema");
    let plan = write_plan(&prefix, "macos", "aarch64", None);
    set_plan_schema(&plan, LINK_PLAN_SCHEMA_VERSION + 1);

    assert_eq!(
        link_plan_schema(&fs::read(&plan).expect("plan bytes")),
        Ok(LinkPlanSchema::Newer(LINK_PLAN_SCHEMA_VERSION + 1))
    );
    let error = cargo_plan("macos", "aarch64", "", &prefix, &plan).expect_err("newer plan");
    assert!(error.contains("RIPHT_LINK_PLAN_NEWER"), "{error}");
}

#[test]
fn a_current_plan_refuses_the_coroutine_context_field() {
    let (_prefix_dir, prefix) = prefix("current-schema-context");
    let plan = write_older_plan(&prefix);
    set_plan_schema(&plan, LINK_PLAN_SCHEMA_VERSION);

    let error = cargo_plan("macos", "aarch64", "", &prefix, &plan).expect_err("unknown field");
    assert!(error.contains("swoole_coroutine_context"), "{error}");
}

#[test]
fn prefix_selection_names_an_older_staged_plan() {
    let (_prefix_dir, prefix) = prefix("selection-older-schema");
    let plan = write_older_plan(&prefix);

    let error = select_php_prefix(
        "macos",
        "aarch64",
        "",
        &PrefixCandidates::Explicit(prefix.clone()),
        never_queried,
    )
    .expect_err("an older staged plan is refused");
    let PrefixSelectionError::ExplicitInvalid { cause, .. } = &error else {
        panic!("{error:?}");
    };
    assert_eq!(
        cause,
        &PrefixValidationError::UnsupportedLinkPlanSchema {
            path: plan,
            found: 5
        }
    );
    let message = cause.to_string();
    assert!(message.contains("RIPHT_LINK_PLAN_OUTDATED"), "{message}");
}

#[cfg(unix)]
#[test]
fn prefix_validation_requires_complete_static_php_prefix() {
    let (_prefix_dir, prefix) = prefix("validation");
    assert!(ensure_php_prefix(&prefix, "macos", "aarch64", "", query_libs).is_ok());
    assert_eq!(LINK_PLAN, "ripht-link-plan.json");
    assert!(is_docs_rs(Some("1")));

    // A macOS prefix without a staged plan is complete when php-config can
    // supply the directives.
    write_php_config(&prefix, "-lz");
    write_compiler_rt(&prefix);
    fs::remove_file(prefix.join("lib").join(LINK_PLAN)).expect("remove plan");
    assert!(
        ensure_php_prefix(&prefix, "macos", "aarch64", "", query_libs).is_ok(),
        "a prefix with no staged link plan must still be usable"
    );
    assert_eq!(
        fallback_prefixes("/tmp/ripht")[0],
        PathBuf::from("/tmp/ripht/.ripht/php")
    );
}

#[test]
fn a_libphp_that_archives_php_clis_own_sapi_object_is_recognized() {
    let (_prefix_dir, prefix) = prefix("cli-sapi-member");

    write_static_archive(&prefix, &["zend_jit.o"]);
    assert!(!libphp_contains_cli_sapi(&prefix).expect("readable archive"));
    write_static_archive(&prefix, &["zend_jit.o", "php_cli.o"]);
    assert!(libphp_contains_cli_sapi(&prefix).expect("readable archive"));
    write_gnu_static_archive(&prefix, &["php_cli_server.o", "php_cli.o"]);
    assert!(libphp_contains_cli_sapi(&prefix).expect("readable archive"));
}

#[test]
fn php_version_id_reads_the_prefix_version_header() {
    let (_prefix_dir, prefix) = prefix("php-version-id");
    fs::remove_file(prefix.join("include/php/main/php_version.h")).expect("remove header");
    assert_eq!(php_version_id(&prefix), None);

    write_php_version_header(&prefix, "8.5.14");
    assert_eq!(php_version_id(&prefix), Some(80_514));

    write_php_version_header(&prefix, "8.6.0RC4");
    assert_eq!(php_version_id(&prefix), Some(80_600));

    fs::write(
        prefix.join("include/php/main/php_version.h"),
        b"#define PHP_VERSION_ID_EXTRA 1\n#define PHP_VERSION_ID\n",
    )
    .expect("replace php_version.h");
    assert_eq!(php_version_id(&prefix), None);
}

#[test]
fn a_prefix_without_compiled_jit_is_selectable() {
    let (_prefix_dir, prefix) = prefix("selection-no-jit");
    write_php_config_header_contents(&prefix, b"#undef HAVE_JIT\n");
    write_static_archive(&prefix, &["main.o"]);
    write_plan(&prefix, "macos", "aarch64", None);

    ensure_php_prefix(&prefix, "macos", "aarch64", "", query_libs)
        .expect("compiled JIT is checked on Ripht's shipped runtimes, not on a user's prefix");
}

#[test]
fn prefix_validation_refuses_php_below_the_security_floor() {
    let (_prefix_dir, prefix) = prefix("security-floor");
    ensure_php_prefix(&prefix, "macos", "aarch64", "", query_libs).expect("8.5.14 is patched");

    for (version, code) in [
        ("8.5.10", "RIPHT_PHP_SECURITY_FLOOR"),
        ("8.5.11", "RIPHT_PHP_SECURITY_FLOOR"),
        ("8.4.28", "RIPHT_PHP_SECURITY_FLOOR"),
        ("8.5.13", "RIPHT_PHP_SECURITY_FLOOR"),
        ("8.6.0", "RIPHT_PHP_SECURITY_FLOOR"),
        ("8.6.0beta3", "RIPHT_PHP_SECURITY_FLOOR"),
        ("8.6.0RC4", "RIPHT_PHP_SECURITY_FLOOR"),
        ("8.6.0RC5", "RIPHT_PHP_SECURITY_FLOOR"),
        ("8.3.36", "RIPHT_PHP_VERSION_OUT_OF_RANGE"),
        ("8.7.0alpha1", "RIPHT_PHP_VERSION_OUT_OF_RANGE"),
    ] {
        write_php_version_header(&prefix, version);
        let error =
            ensure_php_prefix(&prefix, "macos", "aarch64", "", query_libs).expect_err(version);
        assert!(error.starts_with(code), "{version}: {error}");
    }

    for version in ["8.4.29", "8.6.1"] {
        write_php_version_header(&prefix, version);
        ensure_php_prefix(&prefix, "macos", "aarch64", "", query_libs).expect(version);
    }
}

#[test]
fn prefix_validation_refuses_an_unreadable_php_version() {
    let (_prefix_dir, prefix) = prefix("version-unreadable");
    fs::write(
        prefix.join("include/php/main/php_version.h"),
        b"#define PHP_VERSION_ID 80513\n",
    )
    .expect("php_version.h");
    let error = ensure_php_prefix(&prefix, "macos", "aarch64", "", query_libs)
        .expect_err("a prefix must declare its release");
    assert!(error.starts_with("RIPHT_PHP_VERSION_UNREADABLE"), "{error}");
}

#[test]
fn prefix_validation_refuses_thread_safe_php() {
    let (_prefix_dir, prefix) = prefix("zts");
    write_php_config_header_contents(&prefix, b"#define HAVE_JIT 1\n#define ZTS 1\n");
    let error = ensure_php_prefix(&prefix, "macos", "aarch64", "", query_libs)
        .expect_err("a ZTS prefix is refused");
    assert!(error.starts_with("RIPHT_PHP_ZTS_UNSUPPORTED"), "{error}");

    write_php_config_header_contents(&prefix, b"#define HAVE_JIT 1\n/* #undef ZTS */\n");
    ensure_php_prefix(&prefix, "macos", "aarch64", "", query_libs).expect("non-ZTS");
}

#[test]
fn a_config_header_that_cannot_be_read_is_named() {
    let (_prefix_dir, prefix) = prefix("config-header");
    let main = prefix.join("include").join("php").join("main");
    let header = main.join("php_config.h");
    fs::remove_file(&header).unwrap();
    let missing = ensure_php_prefix(&prefix, "macos", "aarch64", "", never_queried);
    fs::create_dir(&header).unwrap();
    let unreadable = ensure_php_prefix(&prefix, "macos", "aarch64", "", never_queried);

    for error in [missing.unwrap_err(), unreadable.unwrap_err()] {
        assert!(
            error.starts_with("RIPHT_PHP_CONFIG_HEADER_UNREADABLE")
                && error.contains(header.to_str().unwrap()),
            "{error}"
        );
    }
}

#[test]
fn a_config_header_with_text_that_is_not_utf_8_is_still_checked_for_zts() {
    let (_prefix_dir, prefix) = prefix("zts-latin-1");
    write_php_config_header_contents(&prefix, b"/* caf\xe9 */\n#define ZTS 1\n");

    let error = ensure_php_prefix(&prefix, "macos", "aarch64", "", never_queried).unwrap_err();

    assert!(error.starts_with("RIPHT_PHP_ZTS_UNSUPPORTED"), "{error}");
}

#[test]
fn prefix_validation_refuses_a_release_that_disagrees_with_its_version_id() {
    let (_prefix_dir, prefix) = prefix("version-id-mismatch");
    for (declared, found) in [
        ("#define PHP_VERSION_ID 80428", "80428"),
        ("", "no PHP_VERSION_ID"),
    ] {
        fs::write(
            prefix.join("include/php/main/php_version.h"),
            format!("#define PHP_VERSION \"8.5.14\"\n{declared}\n"),
        )
        .expect("php_version.h");
        let error = ensure_php_prefix(&prefix, "macos", "aarch64", "", query_libs)
            .expect_err("the layout selector must match the release");
        assert_eq!(
            error,
            format!(
                "RIPHT_PHP_VERSION_ID_MISMATCH: PHP_VERSION 8.5.14 requires PHP_VERSION_ID 80514, found {found}"
            )
        );
    }
}

#[test]
fn prefix_validation_refuses_thread_safe_php_however_the_define_is_spaced() {
    let (_prefix_dir, prefix) = prefix("zts-spaced");
    for config in [
        &b"#  define ZTS 1\n"[..],
        b"# define ZTS 1\n",
        b"#define\tZTS 1\n",
    ] {
        write_php_config_header_contents(&prefix, config);
        let error = ensure_php_prefix(&prefix, "macos", "aarch64", "", query_libs)
            .expect_err("a ZTS prefix is refused");
        assert!(error.starts_with("RIPHT_PHP_ZTS_UNSUPPORTED"), "{error}");
    }
}

#[test]
fn a_version_selector_refuses_a_prefix_of_another_branch() {
    let (_prefix_dir, prefix) = prefix("selected-branch");
    let selected = |version| PrefixCandidates::Selected {
        version,
        prefix: prefix.clone(),
    };
    select_php_prefix("macos", "aarch64", "", &selected("8.5"), query_libs)
        .expect("8.5.14 is an 8.5 prefix");

    let error = select_php_prefix("macos", "aarch64", "", &selected("8.4"), query_libs)
        .expect_err("an 8.5 prefix never stands in for 8.4");
    let PrefixSelectionError::SelectedInvalid { version, cause, .. } = error else {
        panic!("{error:?}");
    };
    assert_eq!(version, "8.4");
    assert!(
        cause
            .to_string()
            .starts_with("RIPHT_PHP_VERSION_BRANCH_MISMATCH"),
        "{cause}"
    );
}

#[test]
fn the_8_5_selector_skips_a_fallback_of_another_branch() {
    let home = TempDir::new().unwrap();
    let home = home.path().to_str().unwrap();
    let [first, second, _] = fallback_prefixes(home);
    for (fallback, version) in [(&first, "8.4.29"), (&second, "8.5.14")] {
        let (_prefix_dir, prefix) = prefix("fallback-branch");
        write_php_version_header(&prefix, version);
        fs::create_dir_all(fallback.parent().unwrap()).unwrap();
        fs::rename(prefix, fallback).unwrap();
    }

    for (version, expected) in [(None, &first), (Some("8.5"), &second)] {
        let candidates = prefix_candidates(Some(home), version, None).unwrap();
        let selected =
            select_php_prefix("macos", "aarch64", "", &candidates, never_queried).unwrap();
        assert_eq!(selected.path(), expected, "{version:?}");
    }

    let error = select_php_prefix(
        "macos",
        "aarch64",
        "",
        &PrefixCandidates::Fallbacks {
            version: Some("8.5"),
            prefixes: vec![first.clone()],
        },
        never_queried,
    )
    .unwrap_err();
    assert_eq!(
        error,
        PrefixSelectionError::NoUsableFallback {
            rejected: vec![(
                first,
                PrefixValidationError::BranchMismatch {
                    selected: "8.5",
                    found: PhpRelease::parse("8.4.29").unwrap(),
                }
            )],
        }
    );
}

#[test]
fn cli_sapi_detection_refuses_truncated_archive_members() {
    let (_prefix_dir, prefix) = prefix("cli-sapi-truncated");
    let mut bytes = b"!<arch>\n".to_vec();
    append_archive_member_header(&mut bytes, "php_cli.o/", 1_000_000);
    fs::write(prefix.join("lib/libphp.a"), bytes).expect("truncated archive");

    let error =
        libphp_contains_cli_sapi(&prefix).expect_err("a truncated archive member must be refused");
    assert!(error.contains("truncated member body"), "{error}");
}

#[test]
fn fallback_selection_skips_incomplete_prefixes() {
    let (_incomplete_dir, incomplete) = prefix("fallback-incomplete");
    // This macOS fixture remains incomplete because libphp is missing, not
    // because its plan source is unusable.
    fs::remove_file(incomplete.join("lib/libphp.a")).expect("remove libphp.a");
    let (_complete_dir, complete) = prefix("fallback-complete");

    let selected = select_php_prefix(
        "macos",
        "aarch64",
        "",
        &any_branch(vec![incomplete.clone(), complete.clone()]),
        query_libs,
    )
    .expect("complete fallback");

    assert_eq!(selected.path(), complete);
    assert!(matches!(selected.input(), LinkPlanInput::Staged(_)));
    assert!(!selected.plan().directives.is_empty());
}

#[test]
fn explicit_incomplete_prefix_fails_without_trying_fallbacks() {
    let (_explicit_dir, explicit) = prefix("explicit-incomplete");
    fs::remove_dir_all(explicit.join("include")).expect("remove headers");
    let _fallback = prefix("explicit-fallback");

    let error = select_php_prefix(
        "macos",
        "aarch64",
        "",
        &PrefixCandidates::Explicit(explicit.clone()),
        query_libs,
    )
    .expect_err("invalid explicit prefix");

    assert_eq!(
        error,
        PrefixSelectionError::ExplicitInvalid {
            prefix: explicit.clone(),
            cause: PrefixValidationError::MissingHeaders,
        }
    );
}

#[cfg(unix)]
#[test]
fn prefix_selection_uses_the_target_specific_plan_source() {
    let (_macos_only_dir, macos_only) = prefix("target-macos-derived");
    fs::remove_file(macos_only.join("lib").join(LINK_PLAN)).expect("remove plan");
    write_php_config(&macos_only, "-lz");
    write_compiler_rt(&macos_only);

    assert!(ensure_php_prefix(&macos_only, "macos", "aarch64", "", query_libs).is_ok());
    assert!(matches!(
        link_plan_input(&macos_only, "macos"),
        Ok(LinkPlanInput::Derived)
    ));
    let error = ensure_php_prefix(&macos_only, "linux", "x86_64", "musl", never_queried)
        .expect_err("Linux must not treat php-config as a link-plan source");
    assert!(error.contains(LINK_PLAN), "{error}");

    let (_linux_dir, linux) = prefix("target-linux-staged");
    write_plan(&linux, "linux", "x86_64", None);
    let selected = select_php_prefix(
        "linux",
        "x86_64",
        "musl",
        &any_branch(vec![macos_only.clone(), linux.clone()]),
        never_queried,
    )
    .expect("Linux staged fallback");

    assert_eq!(selected.path(), linux);
    assert!(matches!(
        select_php_prefix(
            "linux",
            "x86_64",
            "musl",
            &PrefixCandidates::Explicit(macos_only.clone()),
            never_queried,
        ),
        Err(PrefixSelectionError::ExplicitInvalid { prefix, .. })
            if prefix == macos_only
    ));
}

#[test]
fn linux_accepts_only_the_canonical_plan_name() {
    let (_prefix_dir, prefix) = prefix("linux-plan-name");
    let current = write_plan(&prefix, "linux", "x86_64", None);

    let LinkPlanInput::Staged(staged) =
        link_plan_input(&prefix, "linux").expect("current Linux plan")
    else {
        panic!("Linux must select a staged plan");
    };
    assert_eq!(staged.path(), current);

    let noncanonical = prefix.join("lib").join("other-link-plan.json");
    fs::rename(&current, &noncanonical).expect("noncanonical plan name");
    let error = link_plan_input(&prefix, "linux").expect_err("noncanonical name must be refused");
    assert!(
        error.contains(LINK_PLAN),
        "refusal should name the canonical plan: {error}"
    );
}

#[cfg(unix)]
#[test]
fn linux_requires_a_plan_even_when_php_config_exists() {
    let (_prefix_dir, prefix) = prefix("linux-plan-required");
    fs::remove_file(prefix.join("lib").join(LINK_PLAN)).expect("remove plan");
    write_php_config(&prefix, "-lz");

    let error = ensure_php_prefix(&prefix, "linux", "x86_64", "musl", never_queried)
        .expect_err("Linux must require its staged plan");

    assert!(error.contains("RIPHT_LINK_PLAN_REQUIRED"));
    assert!(error.contains(LINK_PLAN));
}

#[test]
fn unsupported_targets_fail_before_prefix_or_plan_validation() {
    let (_prefix_dir, prefix) = prefix("unsupported-target");

    assert_eq!(
        select_php_prefix(
            "freebsd",
            "x86_64",
            "",
            &PrefixCandidates::Explicit(prefix.clone()),
            never_queried,
        ),
        Err(PrefixSelectionError::UnsupportedTarget(
            "freebsd".to_string()
        ))
    );
    assert!(
        link_plan_input(&prefix, "freebsd")
            .expect_err("unsupported target")
            .contains("RIPHT_STATIC_PHP_TARGET_UNSUPPORTED")
    );
    let error =
        match cargo_plan_from_bytes("freebsd", "x86_64", "", &prefix, b"{}", "unsupported plan") {
            Ok(_) => panic!("unsupported plan target must fail"),
            Err(error) => error,
        };
    assert!(error.contains("unsupported"));
}

#[test]
fn prefix_validation_requires_usable_headers() {
    let (_prefix_dir, prefix) = prefix("validation-contract");

    // A staged plan is authoritative. Selection validates it before accepting
    // the prefix, so a fallback may continue to a complete generation.
    let plan = prefix.join("lib").join(LINK_PLAN);
    let mut schema_three_plan: serde_json::Value =
        serde_json::from_slice(&fs::read(&plan).expect("read plan")).expect("parse plan");
    schema_three_plan["schema_version"] = 3.into();
    fs::write(
        &plan,
        serde_json::to_vec(&schema_three_plan).expect("encode schema-3 plan"),
    )
    .expect("write schema-3 plan");
    for error in [
        cargo_plan("macos", "aarch64", "", &prefix, &plan)
            .map(|_| ())
            .expect_err("a schema-3 plan must be refused when it is read"),
        ensure_php_prefix(&prefix, "macos", "aarch64", "", query_libs)
            .expect_err("a bad staged plan must make the prefix unusable"),
    ] {
        assert!(error.contains("RIPHT_LINK_PLAN_OUTDATED"), "{error}");
    }
    let error = select_php_prefix(
        "macos",
        "aarch64",
        "",
        &PrefixCandidates::Explicit(prefix.clone()),
        query_libs,
    )
    .expect_err("a malformed explicit plan must preserve its cause");
    let PrefixSelectionError::ExplicitInvalid { cause, .. } = error else {
        panic!("{error:?}")
    };
    assert!(
        matches!(
            cause,
            PrefixValidationError::UnsupportedLinkPlanSchema { found: 3, .. }
        ),
        "{cause:?}"
    );
    assert!(
        cause.to_string().starts_with("RIPHT_LINK_PLAN_OUTDATED:"),
        "the build diagnostic marker must remain reachable: {cause}"
    );

    // Every required header, one at a time — so a header added to the contract
    // is automatically covered here, and one the shim needs but the contract
    // omits cannot pass by being untested.
    for header in REQUIRED_PHP_HEADERS {
        write_plan(&prefix, "macos", "aarch64", None);
        let path = prefix.join("include/php").join(header);
        fs::remove_file(&path).expect("remove header");
        let error = ensure_php_prefix(&prefix, "macos", "aarch64", "", query_libs)
            .expect_err("a prefix without a header the shim needs");
        assert_eq!(error, "required PHP headers are missing", "{header}");
        fs::write(&path, b"header").expect("restore header");
    }
}

#[cfg(unix)]
#[test]
fn prefix_without_a_plan_or_php_config_is_refused() {
    let (_prefix_dir, prefix) = prefix("no-directive-source");
    fs::remove_file(prefix.join("lib").join(LINK_PLAN)).expect("remove plan");

    // Accepting this prefix defers the same rejection to the build, past the
    // point where another fallback could have been tried — and past the point
    // where a host has already handed it to a worker.
    let error = ensure_php_prefix(&prefix, "macos", "aarch64", "", query_libs)
        .expect_err("runtime validation must refuse it too");
    assert!(
        error.contains("bin/php-config"),
        "the refusal must name what is missing: {error}"
    );

    write_php_config(&prefix, "-lz");
    write_compiler_rt(&prefix);

    assert!(ensure_php_prefix(&prefix, "macos", "aarch64", "", query_libs).is_ok());
    ensure_php_prefix(&prefix, "macos", "aarch64", "", query_libs)
        .expect("bin/php-config is enough to derive directives from");
}

#[cfg(unix)]
#[test]
fn fallback_selection_skips_an_unusable_derived_plan() {
    let (_unusable_dir, unusable) = prefix("fallback-derived-unusable");
    fs::remove_file(unusable.join("lib").join(LINK_PLAN)).expect("remove plan");
    write_php_config(&unusable, "-lz");

    let (_usable_dir, usable) = prefix("fallback-derived-usable");
    fs::remove_file(usable.join("lib").join(LINK_PLAN)).expect("remove plan");
    write_php_config(&usable, "-lz");
    write_compiler_rt(&usable);

    let selected = select_php_prefix(
        "macos",
        "aarch64",
        "",
        &any_branch(vec![unusable.clone(), usable.clone()]),
        query_libs,
    )
    .expect("later derivable fallback");

    assert_eq!(selected.path(), usable);
}

#[cfg(unix)]
#[test]
fn explicit_prefix_with_an_unusable_derived_plan_fails_immediately() {
    let (_explicit_dir, explicit) = prefix("explicit-derived-unusable");
    fs::remove_file(explicit.join("lib").join(LINK_PLAN)).expect("remove plan");
    write_php_config(&explicit, "-lz");

    let _fallback = prefix("explicit-derived-fallback");
    let error = select_php_prefix(
        "macos",
        "aarch64",
        "",
        &PrefixCandidates::Explicit(explicit.clone()),
        query_libs,
    )
    .expect_err("invalid explicit derivation");

    assert!(matches!(
        error,
        PrefixSelectionError::ExplicitInvalid {
            prefix,
            cause: PrefixValidationError::LinkPlanSource(detail),
        } if prefix == explicit
            && detail.contains("RIPHT_LINK_PLAN_REQUIRED")
            && detail.contains("needs exactly one")
    ));
}

/// Choosing the plan's source runs nothing; only a planless macOS candidate's
/// validation runs `php-config`, once.
#[cfg(unix)]
#[test]
fn only_a_planless_macos_prefix_queries_php_config_once() {
    let (_staged_dir, staged) = prefix("query-staged");
    let mut queried = Vec::new();
    select_php_prefix(
        "macos",
        "aarch64",
        "",
        &PrefixCandidates::Explicit(staged.clone()),
        |path: &Path| {
            queried.push(path.to_path_buf());
            query_libs(path)
        },
    )
    .expect("a staged prefix");
    assert!(queried.is_empty(), "a staged plan ran {queried:?}");

    let (_derived_dir, derived) = prefix("query-derived");
    fs::remove_file(derived.join("lib").join(LINK_PLAN)).expect("remove plan");
    let marker = derived.join("ran");
    write_php_config(
        &derived,
        // `write_php_config` single-quotes the text; this closes the quote.
        &format!("-lz'; touch '{}'; echo '", marker.display()),
    );
    assert_eq!(
        link_plan_input(&derived, "macos"),
        Ok(LinkPlanInput::Derived)
    );
    assert!(
        !marker.exists(),
        "choosing the plan's source ran php-config"
    );

    let mut queried = Vec::new();
    let _ = select_php_prefix(
        "macos",
        "aarch64",
        "",
        &PrefixCandidates::Explicit(derived.clone()),
        |path: &Path| {
            queried.push(path.to_path_buf());
            query_libs(path)
        },
    );
    assert_eq!(queried, [derived.join(PHP_CONFIG)]);
}

/// A fallback whose `php-config` cannot be run is unverified, not unusable:
/// selection stops there rather than link a different PHP.
#[cfg(unix)]
#[test]
fn an_unrunnable_fallback_query_stops_selection() {
    let (_derived_dir, derived) = prefix("fallback-query-unrunnable");
    fs::remove_file(derived.join("lib").join(LINK_PLAN)).expect("remove plan");
    write_php_config(&derived, "-lz");
    let (_staged_dir, staged) = prefix("fallback-query-unrunnable-staged");
    let unrunnable: [fn(PathBuf) -> PhpConfigQueryError; 4] = [
        |path| PhpConfigQueryError::TimedOut {
            path,
            deadline: std::time::Duration::from_secs(10),
        },
        |path| PhpConfigQueryError::Spawn {
            path,
            source: std::io::Error::other("injected"),
        },
        |path| PhpConfigQueryError::Read {
            path,
            source: std::io::Error::other("injected"),
        },
        |path| PhpConfigQueryError::Wait {
            path,
            source: std::io::Error::other("injected"),
        },
    ];

    for error in unrunnable {
        let selection = select_php_prefix(
            "macos",
            "aarch64",
            "",
            &any_branch(vec![derived.clone(), staged.clone()]),
            |path: &Path| Err(error(path.to_path_buf())),
        );
        assert!(
            matches!(
                &selection,
                Err(PrefixSelectionError::FallbackUnverified {
                    prefix,
                    cause: PrefixValidationError::PhpConfigUnavailable(detail),
                }) if *prefix == derived
                    && *detail == error(derived.join(PHP_CONFIG)).to_string()
            ),
            "{selection:?}"
        );
    }
}

/// Output the contract refuses rejects the candidate, and selection moves on.
#[cfg(unix)]
#[test]
fn refused_fallback_query_output_skips_the_candidate() {
    use std::os::unix::process::ExitStatusExt;

    let (_derived_dir, derived) = prefix("fallback-query-refused");
    fs::remove_file(derived.join("lib").join(LINK_PLAN)).expect("remove plan");
    write_php_config(&derived, "-lz");
    let (_staged_dir, staged) = prefix("fallback-query-refused-staged");
    let refused: [fn(PathBuf) -> PhpConfigQueryError; 3] = [
        |path| PhpConfigQueryError::Failed {
            path,
            status: std::process::ExitStatus::from_raw(3 << 8),
        },
        |path| PhpConfigQueryError::OutputTooLarge { path, limit: 1 },
        |path| PhpConfigQueryError::NotUtf8 {
            path,
            source: String::from_utf8(vec![0xff]).expect_err("0xff"),
        },
    ];

    for error in refused {
        let selected = select_php_prefix(
            "macos",
            "aarch64",
            "",
            &any_branch(vec![derived.clone(), staged.clone()]),
            |path: &Path| Err(error(path.to_path_buf())),
        )
        .expect("the staged fallback");
        assert_eq!(selected.path(), staged);

        let cause = ensure_php_prefix(&derived, "macos", "aarch64", "", |path: &Path| {
            Err(error(path.to_path_buf()))
        })
        .expect_err("refused output");
        assert!(cause.starts_with("RIPHT_PHP_CONFIG_INVALID: "), "{cause}");
    }
}

#[test]
fn no_usable_fallback_lists_every_rejected_candidate() {
    let (_no_library_dir, no_library) = prefix("fallback-rejected-library");
    fs::remove_file(no_library.join("lib/libphp.a")).expect("remove libphp.a");
    let (_no_headers_dir, no_headers) = prefix("fallback-rejected-headers");
    fs::remove_dir_all(no_headers.join("include")).expect("remove headers");

    assert_eq!(
        select_php_prefix(
            "linux",
            "x86_64",
            "musl",
            &any_branch(vec![no_library.clone(), no_headers.clone()]),
            never_queried,
        ),
        Err(PrefixSelectionError::NoUsableFallback {
            rejected: vec![
                (
                    no_library.clone(),
                    PrefixValidationError::MissingStaticLibrary
                ),
                (no_headers.clone(), PrefixValidationError::MissingHeaders),
            ],
        })
    );
}

#[cfg(unix)]
#[test]
fn macos_derivation_requires_an_executable_php_config() {
    let (_prefix_dir, prefix) = prefix("php-config-not-executable");
    fs::remove_file(prefix.join("lib").join(LINK_PLAN)).expect("remove plan");
    let php_config = prefix.join(PHP_CONFIG);
    fs::create_dir_all(php_config.parent().expect("bin parent")).expect("bin");
    fs::write(&php_config, "#!/bin/sh\necho '-lz'\n").expect("php-config");

    let error = ensure_php_prefix(&prefix, "macos", "aarch64", "", query_libs)
        .expect_err("a non-executable php-config must be refused");
    assert!(
        error.contains("RIPHT_PHP_CONFIG_UNAVAILABLE") && error.contains("could not start"),
        "the refusal must preserve the execution cause: {error}"
    );
}

#[cfg(unix)]
#[test]
fn macos_derivation_requires_php_config_linker_output() {
    let (_prefix_dir, prefix) = prefix("php-config-empty");
    fs::remove_file(prefix.join("lib").join(LINK_PLAN)).expect("remove plan");
    write_php_config(&prefix, "");

    let error = ensure_php_prefix(&prefix, "macos", "aarch64", "", query_libs)
        .expect_err("an empty php-config result must be refused");
    assert!(
        error.contains("RIPHT_PHP_CONFIG_INVALID") && error.contains("no linker inputs"),
        "the refusal must name the unusable output: {error}"
    );
}

#[cfg(unix)]
#[test]
fn macos_derivation_requires_utf8_php_config_output() {
    use std::os::unix::fs::PermissionsExt;

    let (_prefix_dir, prefix) = prefix("php-config-non-utf8");
    fs::remove_file(prefix.join("lib").join(LINK_PLAN)).expect("remove plan");
    let php_config = prefix.join(PHP_CONFIG);
    fs::create_dir_all(php_config.parent().expect("bin parent")).expect("bin");
    fs::write(&php_config, "#!/bin/sh\nprintf '\\377'\n").expect("php-config");
    fs::set_permissions(&php_config, fs::Permissions::from_mode(0o755)).expect("php-config mode");

    let error = ensure_php_prefix(&prefix, "macos", "aarch64", "", query_libs)
        .expect_err("non-UTF-8 php-config output must be refused");
    assert!(
        error.contains("RIPHT_PHP_CONFIG_INVALID") && error.contains("non-UTF-8 output"),
        "the refusal must name the unusable encoding: {error}"
    );
}

#[cfg(unix)]
#[test]
fn macos_derivation_requires_a_successful_php_config() {
    use std::os::unix::fs::PermissionsExt;

    let (_prefix_dir, prefix) = prefix("php-config-failure");
    fs::remove_file(prefix.join("lib").join(LINK_PLAN)).expect("remove plan");
    let php_config = prefix.join(PHP_CONFIG);
    fs::create_dir_all(php_config.parent().expect("bin parent")).expect("bin");
    fs::write(&php_config, "#!/bin/sh\nexit 23\n").expect("php-config");
    fs::set_permissions(&php_config, fs::Permissions::from_mode(0o755)).expect("php-config mode");

    let error = ensure_php_prefix(&prefix, "macos", "aarch64", "", query_libs)
        .expect_err("a failing php-config must be refused");
    assert!(
        error.contains("RIPHT_PHP_CONFIG_INVALID") && error.contains("23"),
        "the refusal must preserve the exit status: {error}"
    );
}

#[cfg(unix)]
#[test]
fn generation_refuses_a_php_config_naming_no_libraries() {
    let (_prefix_dir, prefix) = prefix("empty-libs");
    write_php_config(&prefix, "");
    // The empty library list is the only thing wrong with this prefix, so a
    // plan comes back rather than a different refusal.
    fs::write(prefix.join("lib/libclang_rt.osx.a"), b"builtins").expect("compiler-rt archive");

    // The search path and the force-load of libphp.a are structural, so a plan
    // derived from nothing still carries two directives and passes the
    // contract, failing instead at link time on undefined symbols.
    let error = generate("macos", "aarch64", "", &prefix, &php_config_libs(&prefix))
        .expect_err("empty --libs must be refused");

    assert_eq!(
        error.to_string(),
        format!(
            "php-config --libs names no libraries for the PHP prefix at {}. Rebuild the prefix with this Ripht",
            prefix.display()
        )
    );
}

#[cfg(unix)]
#[test]
fn generation_places_required_macos_link_inputs_before_compiler_rt() {
    let (_prefix_dir, prefix) = prefix("generated-macos-platform-inputs");
    write_php_config(&prefix, "-lz -lstdc++");
    fs::write(prefix.join("lib/libclang_rt.osx.a"), b"builtins").expect("compiler-rt archive");

    let generated = generate("macos", "aarch64", "", &prefix, &php_config_libs(&prefix))
        .expect("fresh-prefix plan generation");
    let parsed: serde_json::Value =
        serde_json::from_slice(&generated).expect("generated plan JSON");
    let directives = parsed["directives"]
        .as_array()
        .expect("directives array")
        .iter()
        .map(|value| value.as_str().expect("directive string"))
        .collect::<Vec<_>>();
    let compiler_rt = "rustc-link-arg={prefix}/lib/libclang_rt.osx.a";
    let compiler_rt_index = directives
        .iter()
        .position(|directive| *directive == compiler_rt)
        .expect("compiler-rt directive");

    assert_eq!(
        compiler_rt_index,
        directives.len() - 1,
        "compiler-rt should be the final generated directive"
    );

    for required in MACOS_REQUIRED_LINK_DIRECTIVES {
        assert_eq!(
            directives
                .iter()
                .filter(|directive| **directive == required)
                .count(),
            1,
            "generated plan should contain {required} exactly once"
        );
        let required_index = directives
            .iter()
            .position(|directive| *directive == required)
            .expect("required macOS directive");
        assert!(
            required_index < compiler_rt_index,
            "{required} should precede compiler-rt"
        );
    }
    cargo_plan_from_bytes(
        "macos",
        "aarch64",
        "",
        &prefix,
        &generated,
        "generated plan",
    )
    .expect("generated plan satisfies the macOS contract");
}

#[cfg(unix)]
#[test]
fn generation_refuses_absent_or_ambiguous_compiler_rt() {
    let (_prefix_dir, prefix) = prefix("compiler-rt");
    write_php_config(&prefix, "-lz");

    let error = generate("macos", "aarch64", "", &prefix, &php_config_libs(&prefix))
        .expect_err("a prefix with no compiler-rt must be refused");
    assert!(
        matches!(&error, LinkPlanGenerateError::CompilerRt { found: 0 }),
        "expected a refusal naming the count: {error}"
    );

    for name in ["libclang_rt.osx.a", "libclang_rt.profile_osx.a"] {
        fs::write(prefix.join("lib").join(name), b"builtins").expect("compiler-rt archive");
    }

    let error = generate("macos", "aarch64", "", &prefix, &php_config_libs(&prefix))
        .expect_err("two compiler-rt archives leave nothing to choose on");
    assert!(
        matches!(&error, LinkPlanGenerateError::CompilerRt { found: 2 }),
        "expected a refusal naming the count: {error}"
    );

    fs::remove_file(prefix.join("lib/libclang_rt.profile_osx.a"))
        .expect("remove the second archive");
    generate("macos", "aarch64", "", &prefix, &php_config_libs(&prefix))
        .expect("exactly one compiler-rt archive is the answerable case");
}

#[cfg(unix)]
#[test]
fn an_archive_whose_name_will_not_decode_is_refused() {
    use std::os::unix::ffi::OsStrExt;

    let error = archive_name(OsStr::from_bytes(b"libz\xff.a"))
        .expect_err("an undecodable archive name must be refused");
    assert!(
        error.to_string().contains("libz"),
        "the refusal must name the entry: {error}"
    );

    assert_eq!(
        archive_name(OsStr::new("libphp.a")).expect("plain archive"),
        Some("libphp.a".to_string())
    );
    // Not this module's business, so its name never has to decode.
    assert_eq!(
        archive_name(OsStr::from_bytes(b"libz\xff.dylib")).expect("not an archive"),
        None
    );
}

#[test]
fn plan_accepts_declared_source_identity() {
    let (_prefix_dir, prefix) = prefix("source-identity");
    let plan = write_source_plan(
        &prefix,
        serde_json::json!({
            "php_version": "8.5.9",
            "php_tarball": "php-8.5.9.tar.xz",
            "php_tarball_hash": "2e30a7fe5679de1acb776915247bc4bfdf79ef0b",
            "patched_files_sha256": hash(b"patched sources"),
        }),
    );

    let bytes = fs::read(&plan).expect("plan bytes");
    let inspected =
        inspect_link_plan("macos", "aarch64", "", &prefix, &plan).expect("inspected plan");

    assert_eq!(inspected.sha256(), hash(&bytes));
    let source = inspected.source_inputs().expect("source identity");
    assert_eq!(source.php_version(), "8.5.9");
    assert_eq!(source.patched_files_sha256(), hash(b"patched sources"));
    assert_eq!(
        inspected.directives_sha256(),
        hash(format!(
            "{}\n",
            [
                "rustc-link-search=native={prefix}/lib",
                "rustc-link-arg={prefix}/lib/libphp.a",
                "rustc-link-lib=dylib=c++",
                "rustc-link-lib=framework=CoreFoundation",
                "rustc-link-lib=framework=CoreServices",
                "rustc-link-lib=framework=SystemConfiguration",
            ]
            .join("\n")
        ))
    );
    cargo_plan("macos", "aarch64", "", &prefix, &plan).expect("plan with source identity");
}

#[test]
fn plan_rejects_incomplete_source_identity() {
    // A build that cannot say which php-src it used is the failure this field
    // exists to surface, so a half-filled record is refused rather than kept.
    let cases = [
        serde_json::json!({
            "php_version": "",
            "php_tarball": "php-8.5.9.tar.xz",
            "php_tarball_hash": "2e30a7fe",
            "patched_files_sha256": hash(b"sources"),
        }),
        serde_json::json!({
            "php_version": "8.5.9",
            "php_tarball": "php-8.5.9.tar.xz",
            "php_tarball_hash": "",
            "patched_files_sha256": hash(b"sources"),
        }),
        serde_json::json!({
            "php_version": "8.5.9",
            "php_tarball": "php-8.5.9.tar.xz",
            "php_tarball_hash": "2e30a7fe",
            "patched_files_sha256": "not-a-digest",
        }),
    ];

    for (index, source) in cases.into_iter().enumerate() {
        let (_prefix_dir, prefix) = prefix(&format!("source-identity-invalid-{index}"));
        let plan = write_source_plan(&prefix, source);
        let error = cargo_plan("macos", "aarch64", "", &prefix, &plan).unwrap_err();
        assert_eq!(
            error, "link plan declares invalid source identity",
            "case {index}"
        );
    }
}

fn write_source_plan(prefix: &Path, source_inputs: serde_json::Value) -> PathBuf {
    let mut directives = vec![
        "rustc-link-search=native={prefix}/lib".to_string(),
        "rustc-link-arg={prefix}/lib/libphp.a".to_string(),
    ];
    directives.extend(MACOS_REQUIRED_LINK_DIRECTIVES.map(str::to_string));
    let plan = serde_json::json!({
        "schema_version": LINK_PLAN_SCHEMA_VERSION,
        "target": {"os": "macos", "arch": "aarch64", "env": ""},
        "archives": [{"path": "lib/libphp.a", "sha256": archive_hash(prefix)}],
        "directives": directives,
        "directives_sha256": hash(format!("{}\n", directives.join("\n"))),
        "platform_inputs": {
            "compiler_sha256": hash(b"compiler"),
            "sdk_sha256": hash(b"sdk")
        },
        "source_inputs": source_inputs,
    });
    let path = prefix.join("lib").join(LINK_PLAN);
    fs::write(&path, serde_json::to_vec(&plan).expect("json")).expect("plan");
    path
}

#[test]
fn unset_and_8_5_version_selectors_search_the_fallbacks_in_order() {
    for version in [None, Some("8.5")] {
        for (home, prefixes) in [
            (Some("/home/dev"), fallback_prefixes("/home/dev").to_vec()),
            (None, vec![PathBuf::from("/usr/local")]),
        ] {
            assert_eq!(
                prefix_candidates(home, version, None),
                Ok(PrefixCandidates::Fallbacks { version, prefixes })
            );
        }
    }
}

#[test]
fn the_8_6_version_selector_names_one_prefix_without_fallbacks() {
    let candidates = prefix_candidates(Some("/home/dev"), Some("8.6"), None).expect("8.6");

    assert_eq!(
        candidates,
        PrefixCandidates::Selected {
            version: "8.6",
            prefix: PathBuf::from("/home/dev/.ripht/php86"),
        }
    );
    assert_eq!(
        candidates.paths(),
        [PathBuf::from("/home/dev/.ripht/php86")]
    );
    assert_eq!(
        prefix_candidates(None, Some("8.6"), None),
        Err(PhpVersionSelectionError::HomeUnset { version: "8.6" })
    );
}

#[test]
fn the_8_4_version_selector_names_one_prefix_without_fallbacks() {
    let candidates = prefix_candidates(Some("/home/dev"), Some("8.4"), None).expect("8.4");

    assert_eq!(
        candidates,
        PrefixCandidates::Selected {
            version: "8.4",
            prefix: PathBuf::from("/home/dev/.ripht/php84"),
        }
    );
    assert_eq!(
        prefix_candidates(None, Some("8.4"), None),
        Err(PhpVersionSelectionError::HomeUnset { version: "8.4" })
    );
    assert_eq!(PHP_VERSION_SELECTORS, ["8.4", "8.5", "8.6"]);
}

#[test]
fn unknown_version_selectors_fail_listing_the_accepted_values() {
    for value in ["9.9", "8", "8.6.0", ""] {
        let error =
            prefix_candidates(Some("/home/dev"), Some(value), None).expect_err("unknown selector");

        assert_eq!(
            error,
            PhpVersionSelectionError::Unsupported(value.to_string())
        );
        let message = error.to_string();
        assert!(message.contains(PHP_VERSION_ENV), "{message}");
        for accepted in PHP_VERSION_SELECTORS {
            assert!(message.contains(accepted), "{message}");
        }
    }
}

#[test]
fn an_explicit_prefix_must_hold_the_php_version_the_selector_names() {
    let explicit = Path::new("/opt/php");
    let candidates = |version| prefix_candidates(None, version, Some(explicit));

    assert_eq!(
        candidates(None),
        Ok(PrefixCandidates::Explicit(explicit.to_path_buf()))
    );
    for version in PHP_VERSION_SELECTORS {
        assert_eq!(
            candidates(Some(version)),
            Ok(PrefixCandidates::Selected {
                version,
                prefix: explicit.to_path_buf(),
            })
        );
    }
    assert_eq!(
        candidates(Some("9.9")),
        Err(PhpVersionSelectionError::Unsupported("9.9".to_owned()))
    );
}

#[test]
fn a_selected_build_of_another_php_version_names_the_settings_that_disagree() {
    let (_prefix_dir, prefix) = prefix("selected-build-version");
    let candidates = prefix_candidates(None, Some("8.4"), Some(&prefix)).unwrap();
    let error = select_php_prefix("macos", "aarch64", "", &candidates, never_queried).unwrap_err();

    for (origin, recovery) in [
        (
            CargoPrefixOrigin::Explicit,
            "RIPHT_PHP_SAPI_PREFIX selects this prefix. Unset RIPHT_PHP_VERSION to link PHP 8.5.14, or set RIPHT_PHP_SAPI_PREFIX to a PHP 8.4 prefix.",
        ),
        (
            CargoPrefixOrigin::Environment,
            "RIPHT_PHP_BUILD selects this build. Unset RIPHT_PHP_VERSION to link PHP 8.5.14, or set RIPHT_PHP_BUILD to a PHP 8.4 build.",
        ),
        (
            CargoPrefixOrigin::Managed,
            "`ripht use` selected this build. Unset RIPHT_PHP_VERSION to link PHP 8.5.14, or run `ripht use 8.4` in this project.",
        ),
    ] {
        for target_os in ["macos", "linux", "windows"] {
            assert_eq!(
                prefix_diagnostic(&error, origin, target_os, Some("8.4")),
                format!(
                    "Cargo can't link the PHP build at '{}'.\nRIPHT_PHP_VERSION_BRANCH_MISMATCH: the prefix holds PHP 8.5.14, and RIPHT_PHP_VERSION=8.4 selects another branch\n{recovery}",
                    prefix.display()
                )
            );
        }
    }
}

#[test]
fn a_missing_project_store_is_refused_even_without_a_project_build() {
    let home = TempDir::new().unwrap();
    let project = home.path().join("ripht.toml");
    fs::write(&project, "[build]\nstore = 'local-store'\n").unwrap();
    let error = managed_php_prefix(
        Some(home.path()),
        |name| (name == PROJECT_ENV).then(|| project.clone().into_os_string()),
        |_| {},
    )
    .err()
    .unwrap();
    assert!(error.to_string().contains("local-store"), "{error}");
}

#[test]
fn a_relative_home_cannot_select_a_build() {
    assert!(managed_php_prefix(Some(Path::new("relative")), |_| None, |_| {}).is_err());
}

#[test]
fn a_build_store_setting_that_names_no_directory_is_refused() {
    let home = TempDir::new().unwrap();
    let missing = home.path().join("missing");
    let file = home.path().join("file");
    fs::write(&file, "").unwrap();
    let selected = |store: &Path| {
        managed_php_prefix(
            Some(home.path()),
            |name| (name == STORE_ENV).then(|| store.into()),
            |_| {},
        )
        .map(|prefix| prefix.is_some())
        .map_err(|error| error.to_string())
    };

    assert_eq!(selected(home.path()), Ok(false));
    for store in [missing, file] {
        assert_eq!(
            selected(&store),
            Err(format!(
                "RIPHT_BUILD_STORE must name an existing directory: {}",
                store.display()
            ))
        );
    }
}

#[test]
fn a_selected_prefix_that_fails_validation_fails_naming_that_prefix() {
    let (_selected_dir, selected) = prefix("selected-incomplete");
    fs::remove_file(selected.join("lib/libphp.a")).expect("remove libphp.a");

    let error = select_php_prefix(
        "macos",
        "aarch64",
        "",
        &PrefixCandidates::Selected {
            version: "8.6",
            prefix: selected.clone(),
        },
        query_libs,
    )
    .expect_err("an unusable selected prefix never falls back");

    assert_eq!(
        error,
        PrefixSelectionError::SelectedInvalid {
            version: "8.6",
            prefix: selected.clone(),
            cause: PrefixValidationError::MissingStaticLibrary,
        }
    );
    assert_eq!(
        error.to_string(),
        format!(
            "RIPHT_PHP_VERSION=8.6 prefix {} is invalid: lib/libphp.a is not a regular file",
            selected.display()
        )
    );
}

/// A complete fixture prefix, removed when the returned directory drops.
fn prefix(name: &str) -> (TempDir, PathBuf) {
    let root = tempfile::Builder::new()
        .prefix(&format!("ripht-build-contract-{name}-"))
        .tempdir()
        .expect("prefix directory");
    let prefix = root.path().to_path_buf();
    fs::create_dir_all(prefix.join("lib")).expect("lib");
    write_static_archive(&prefix, &["zend_jit.o"]);
    // Sourced from the contract, never restated, so a fixture prefix carries
    // exactly the headers the contract requires.
    for header in REQUIRED_PHP_HEADERS {
        let path = prefix.join("include/php").join(header);
        fs::create_dir_all(path.parent().expect("header parent")).expect("header directory");
        fs::write(path, b"header").expect("header");
    }
    write_php_config_header(&prefix);
    write_php_version_header(&prefix, "8.5.14");
    write_plan(&prefix, "macos", "aarch64", None);
    (root, prefix)
}

fn write_php_config_header(prefix: &Path) {
    fs::write(
        prefix.join("include/php/main/php_config.h"),
        b"#define HAVE_JIT 1\n",
    )
    .expect("php_config.h");
}

fn write_php_version_header(prefix: &Path, version: &str) {
    let version_id = PhpRelease::parse(version).expect("release").version_id();
    fs::write(
        prefix.join("include/php/main/php_version.h"),
        format!("#define PHP_VERSION \"{version}\"\n#define PHP_VERSION_ID {version_id}\n"),
    )
    .expect("php_version.h");
}

fn write_php_config_header_contents(prefix: &Path, contents: &[u8]) {
    fs::write(prefix.join("include/php/main/php_config.h"), contents).expect("php_config.h");
}

fn write_static_archive(prefix: &Path, members: &[&str]) {
    let mut bytes = b"!<arch>\n".to_vec();

    for member in members {
        let name = format!("{member}/");
        if name.len() <= 16 {
            append_archive_member(&mut bytes, &name, &[]);
        } else {
            let mut extended_name = vec![0_u8; 20];
            extended_name[..member.len()].copy_from_slice(member.as_bytes());
            append_archive_member(&mut bytes, "#1/20", &extended_name);
        }
    }

    fs::write(prefix.join("lib/libphp.a"), bytes).expect("archive");
}

fn write_gnu_static_archive(prefix: &Path, members: &[&str]) {
    let long_names = members
        .iter()
        .map(|member| format!("{member}/\n"))
        .collect::<String>();
    let mut bytes = b"!<arch>\n".to_vec();
    append_archive_member(&mut bytes, "//", long_names.as_bytes());

    let mut offset = 0;
    for member in members {
        append_archive_member(&mut bytes, &format!("/{offset}"), &[]);
        offset += member.len() + 2;
    }

    fs::write(prefix.join("lib/libphp.a"), bytes).expect("GNU archive");
}

fn append_archive_member(archive: &mut Vec<u8>, name: &str, body: &[u8]) {
    append_archive_member_header(archive, name, body.len());
    archive.extend(body);
    if !body.len().is_multiple_of(2) {
        archive.push(b'\n');
    }
}

fn append_archive_member_header(archive: &mut Vec<u8>, name: &str, body_len: usize) {
    archive.extend(
        format!(
            "{name:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
            0, 0, 0, 0, body_len
        )
        .as_bytes(),
    );
}

fn archive_hash(prefix: &Path) -> String {
    hash(fs::read(prefix.join("lib/libphp.a")).expect("archive bytes"))
}

/// A `bin/php-config` whose `--libs` prints `libs`.
#[cfg(unix)]
fn write_php_config(prefix: &Path, libs: &str) {
    use std::os::unix::fs::PermissionsExt;

    let bin = prefix.join("bin");
    fs::create_dir_all(&bin).expect("bin");

    let path = bin.join("php-config");
    fs::write(&path, format!("#!/bin/sh\necho '{libs}'\n")).expect("php-config");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("php-config mode");
}

#[cfg(unix)]
fn write_compiler_rt(prefix: &Path) {
    fs::write(prefix.join("lib/libclang_rt.osx.a"), b"builtins").expect("compiler-rt archive");
}

fn write_plan(prefix: &Path, os: &str, arch: &str, identity: Option<String>) -> PathBuf {
    let mut directives = vec!["rustc-link-search=native={prefix}/lib".to_string()];
    if os == "macos" {
        directives.push("rustc-link-arg={prefix}/lib/libphp.a".to_string());
        directives.extend(MACOS_REQUIRED_LINK_DIRECTIVES.map(str::to_string));
    } else if os == "linux" {
        directives.extend([
            "rustc-link-arg=-Wl,--whole-archive".to_string(),
            "rustc-link-arg={prefix}/lib/libphp.a".to_string(),
            "rustc-link-arg=-Wl,--no-whole-archive".to_string(),
        ]);
        directives.extend(
            LINUX_REQUIRED_LINK_DIRECTIVES[2..]
                .iter()
                .map(|value| (*value).to_string()),
        );
    }
    let directive_hash = identity.unwrap_or_else(|| hash(format!("{}\n", directives.join("\n"))));
    let plan = serde_json::json!({
        "schema_version": LINK_PLAN_SCHEMA_VERSION,
        "target": {"os": os, "arch": arch, "env": if os == "linux" { "musl" } else { "" }},
        "archives": [{"path": "lib/libphp.a", "sha256": archive_hash(prefix)}],
        "directives": directives,
        "directives_sha256": directive_hash,
        "platform_inputs": {"compiler_sha256": "", "sdk_sha256": ""}
    });
    let path = prefix.join("lib").join(LINK_PLAN);
    fs::write(&path, serde_json::to_vec(&plan).expect("json")).expect("plan");
    path
}

fn write_incomplete_macos_plan(prefix: &Path, missing: &str) -> PathBuf {
    let mut directives = vec![
        "rustc-link-search=native={prefix}/lib".to_string(),
        "rustc-link-arg={prefix}/lib/libphp.a".to_string(),
    ];
    directives.extend(
        MACOS_REQUIRED_LINK_DIRECTIVES
            .into_iter()
            .filter(|directive| *directive != missing)
            .map(str::to_string),
    );
    write_macos_directives_plan(prefix, directives)
}

fn write_directive_plan(prefix: &Path, directive: &str) -> PathBuf {
    let mut directives = vec![directive.to_string()];
    directives.extend(MACOS_REQUIRED_LINK_DIRECTIVES.map(str::to_string));
    write_macos_directives_plan(prefix, directives)
}

fn write_macos_directives_plan(prefix: &Path, directives: Vec<String>) -> PathBuf {
    let plan = serde_json::json!({
        "schema_version": LINK_PLAN_SCHEMA_VERSION,
        "target": {"os": "macos", "arch": "aarch64", "env": ""},
        "archives": [{"path": "lib/libphp.a", "sha256": archive_hash(prefix)}],
        "directives": directives,
        "directives_sha256": hash(format!("{}\n", directives.join("\n"))),
        "platform_inputs": {"compiler_sha256": "", "sdk_sha256": ""}
    });
    let path = prefix.join("lib").join(LINK_PLAN);
    fs::write(&path, serde_json::to_vec(&plan).expect("json")).expect("plan");
    path
}

fn hash(value: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(value.as_ref()))
}

#[test]
fn windows_sapi_shim_defines_select_the_static_php_api() {
    assert_eq!(
        sapi_shim_defines("windows"),
        &[
            "ZEND_WIN32",
            "PHP_WIN32",
            "WIN32",
            "_WINDOWS",
            "WINDOWS",
            "_MBCS",
            "_USE_MATH_DEFINES",
            "PHP_EXPORTS",
            "LIBZEND_EXPORTS",
            "SAPI_EXPORTS",
            "TSRM_EXPORTS",
            "NDEBUG",
            "ZEND_DEBUG=0",
            "ENABLE_INTSAFE_SIGNED_FUNCTIONS",
        ]
    );
}

#[test]
fn windows_crt_static_is_required() {
    assert_eq!(ensure_windows_crt_static("crt-static"), Ok(()));
    assert_eq!(
        ensure_windows_crt_static("fxsr,sse,sse2,crt-static"),
        Ok(())
    );

    for features in ["", "fxsr,sse,sse2", "crt-static-like"] {
        let error = ensure_windows_crt_static(features).expect_err("no crt-static");
        assert!(
            error.starts_with("RIPHT_WINDOWS_CRT_STATIC_REQUIRED"),
            "{error}"
        );
        assert!(error.contains("+crt-static"), "{error}");
    }
}

#[test]
fn windows_prefix_is_selected_through_its_staged_plan() {
    let (_prefix_dir, prefix) = windows_prefix("selected");

    let selected = select_php_prefix(
        "windows",
        "x86_64",
        "msvc",
        &PrefixCandidates::Explicit(prefix.clone()),
        never_queried,
    )
    .expect("a complete Windows prefix is selected");

    assert!(matches!(selected.input(), LinkPlanInput::Staged(_)));
    let directives = &selected.plan().directives;
    for expected in [
        "rustc-link-lib=static:-bundle=php8embed",
        "rustc-link-lib=static:-bundle=libssl",
        "rustc-link-lib=static:-bundle=zlib_a",
        "rustc-link-lib=dylib=ws2_32",
    ] {
        assert!(
            directives.iter().any(|directive| directive == expected),
            "missing {expected}: {directives:?}"
        );
    }
    assert!(
        !directives
            .iter()
            .any(|directive| directive.starts_with("rustc-link-arg=")),
        "every archive must propagate: {directives:?}"
    );
    assert!(ensure_php_prefix(&prefix, "windows", "x86_64", "msvc", never_queried).is_ok());
}

#[test]
fn windows_prefix_with_only_libphp_a_is_refused() {
    let (_prefix_dir, prefix) = windows_prefix("libphp-only");
    fs::remove_file(prefix.join(WINDOWS_EMBED_LIBRARY)).expect("remove embed library");
    write_static_archive(&prefix, &["zend_jit.o"]);

    assert_eq!(
        select_php_prefix(
            "windows",
            "x86_64",
            "msvc",
            &PrefixCandidates::Explicit(prefix.clone()),
            never_queried,
        ),
        Err(PrefixSelectionError::ExplicitInvalid {
            prefix: prefix.clone(),
            cause: PrefixValidationError::MissingWindowsEmbedLibrary,
        })
    );
    assert!(
        PrefixValidationError::MissingWindowsEmbedLibrary
            .to_string()
            .contains(WINDOWS_EMBED_LIBRARY)
    );
}

#[test]
fn windows_prefix_without_a_staged_plan_is_refused() {
    let (_prefix_dir, prefix) = windows_prefix("no-plan");
    fs::remove_file(prefix.join("lib").join(LINK_PLAN)).expect("remove plan");

    let error = link_plan_input(&prefix, "windows").expect_err("Windows has no derivation");
    assert!(error.contains("RIPHT_LINK_PLAN_REQUIRED"), "{error}");
    assert!(error.contains("Windows"), "{error}");
    assert!(error.contains(LINK_PLAN), "{error}");

    let Err(PrefixSelectionError::ExplicitInvalid {
        cause: PrefixValidationError::LinkPlanSource(detail),
        ..
    }) = select_php_prefix(
        "windows",
        "x86_64",
        "msvc",
        &PrefixCandidates::Explicit(prefix.clone()),
        never_queried,
    )
    else {
        panic!("a Windows prefix without a plan must be refused for its plan");
    };
    assert_eq!(detail, error);
}

#[test]
fn windows_gnu_is_refused() {
    let (_prefix_dir, prefix) = windows_prefix("gnu");

    assert_eq!(
        select_php_prefix(
            "windows",
            "x86_64",
            "gnu",
            &PrefixCandidates::Explicit(prefix.clone()),
            never_queried,
        ),
        Err(PrefixSelectionError::UnsupportedTarget(
            "windows-gnu".to_string()
        ))
    );
    let plan = write_windows_plan(&prefix, "gnu", windows_directives());
    let error = cargo_plan("windows", "x86_64", "gnu", &prefix, &plan).unwrap_err();
    assert_eq!(
        error,
        "static PHP link plans are unsupported for target windows/gnu"
    );
}

#[test]
fn windows_plan_refuses_each_missing_floor_directive() {
    let (_prefix_dir, prefix) = windows_prefix("floor");

    for missing in WINDOWS_REQUIRED_LINK_DIRECTIVES {
        let directives = windows_directives()
            .into_iter()
            .filter(|directive| directive != missing)
            .collect();
        let plan = write_windows_plan(&prefix, "msvc", directives);
        let error = cargo_plan("windows", "x86_64", "msvc", &prefix, &plan)
            .expect_err("an incomplete Windows plan must be refused");

        assert!(
            error.contains(missing),
            "the refusal should name {missing}: {error}"
        );
    }

    let mut doubled = windows_directives();
    doubled.push(WINDOWS_REQUIRED_LINK_DIRECTIVES[0].to_string());
    let plan = write_windows_plan(&prefix, "msvc", doubled);
    let error = cargo_plan("windows", "x86_64", "msvc", &prefix, &plan).unwrap_err();
    assert!(
        error.contains(WINDOWS_REQUIRED_LINK_DIRECTIVES[0]),
        "{error}"
    );
}

#[test]
fn windows_plan_refuses_unix_and_undeclared_linker_inputs() {
    let (_prefix_dir, prefix) = windows_prefix("directives");
    fs::write(prefix.join("lib/libphp.a"), b"archive").expect("unix archive");
    let baseline = write_windows_plan(&prefix, "msvc", windows_directives());
    assert!(
        cargo_plan("windows", "x86_64", "msvc", &prefix, &baseline).is_ok(),
        "the baseline Windows plan must be accepted, so each refusal below is its own"
    );

    let refused = "link plan contains a directive the Windows target refuses";
    for (directive, refusal) in [
        ("rustc-link-arg={prefix}/lib/libphp.a", refused),
        ("rustc-link-arg=-lssl", refused),
        ("rustc-link-arg=-Wl,--whole-archive", refused),
        (
            "rustc-link-arg={prefix}/lib/unlisted.lib",
            "link plan references an undeclared static archive",
        ),
        ("rustc-link-arg=/INCLUDE:lxb_url_parse", refused),
        ("rustc-link-arg=C:\\php\\lib\\php8embed.lib", refused),
        ("rustc-link-lib=framework=CoreFoundation", refused),
        ("rustc-link-lib=static=libssl", refused),
    ] {
        let mut directives = windows_directives();
        directives.push(directive.to_string());
        let plan = write_windows_plan(&prefix, "msvc", directives);

        let error = cargo_plan("windows", "x86_64", "msvc", &prefix, &plan).expect_err(directive);
        assert_eq!(error, refusal, "{directive}");
    }
}

#[test]
fn windows_prefix_refuses_php_below_the_security_floor() {
    let (_prefix_dir, prefix) = windows_prefix("security-floor");
    write_php_version_header(&prefix, "8.5.10");
    let error = ensure_php_prefix(&prefix, "windows", "x86_64", "msvc", never_queried)
        .expect_err("8.5.10 is unpatched");
    assert!(error.starts_with("RIPHT_PHP_SECURITY_FLOOR"), "{error}");
}

#[test]
fn a_windows_prefix_without_compiled_jit_is_selectable() {
    let (_prefix_dir, prefix) = windows_prefix("no-jit");
    write_php_config_header_contents(&prefix, b"#define HAVE_OPCACHE 1\n");

    ensure_php_prefix(&prefix, "windows", "x86_64", "msvc", never_queried)
        .expect("compiled JIT is checked on Ripht's shipped runtimes, not on a user's prefix");
}

#[test]
fn a_windows_prefix_without_a_configuration_header_is_refused() {
    let (_prefix_dir, prefix) = windows_prefix("no-config");
    fs::remove_file(prefix.join("include/php/main/php_config.h")).expect("remove php_config.h");

    let error = ensure_php_prefix(&prefix, "windows", "x86_64", "msvc", never_queried)
        .expect_err("thread safety is read from the configuration header");
    assert!(
        error.contains("neither include/php/main/php_config.h nor include/php/main/config.w32.h"),
        "{error}"
    );
}

#[test]
fn windows_prefix_falls_back_to_the_generated_windows_config_header() {
    let (_prefix_dir, prefix) = windows_prefix("config-w32");
    fs::remove_file(prefix.join("include/php/main/php_config.h")).expect("remove php_config.h");
    fs::write(
        prefix.join("include/php/main/config.w32.h"),
        b"#define HAVE_JIT 1\n",
    )
    .expect("config.w32.h");
    assert!(ensure_php_prefix(&prefix, "windows", "x86_64", "msvc", never_queried).is_ok());
}

#[test]
fn windows_prefix_requires_its_platform_headers() {
    for header in WINDOWS_REQUIRED_PHP_HEADERS {
        let (_prefix_dir, prefix) = windows_prefix("headers");
        fs::remove_file(prefix.join("include/php").join(header)).expect("remove header");

        let error = ensure_php_prefix(&prefix, "windows", "x86_64", "msvc", never_queried)
            .expect_err("an incomplete Windows header tree must be refused");
        assert!(
            error.contains(header),
            "the refusal should name {header}: {error}"
        );
    }
}

#[test]
fn windows_archive_directives_propagate_without_a_lib_prefix() {
    assert_eq!(
        propagating_directive_for_target(
            "windows",
            "rustc-link-arg=C:/php/lib/php8embed.lib".to_string()
        ),
        Ok("rustc-link-lib=static:-bundle=php8embed".to_string())
    );
    assert_eq!(
        propagating_directive_for_target(
            "windows",
            "rustc-link-arg=C:/php/lib/libssl.lib".to_string()
        ),
        Ok("rustc-link-lib=static:-bundle=libssl".to_string())
    );
    assert_eq!(
        propagating_directive_for_target("windows", "rustc-link-lib=dylib=ws2_32".to_string()),
        Ok("rustc-link-lib=dylib=ws2_32".to_string())
    );
    for (target, argument) in [
        ("windows", "/x/.lib"),
        ("macos", "-Wl,/opt/php/lib/php8embed.lib"),
    ] {
        assert_eq!(
            propagating_directive_for_target(target, format!("rustc-link-arg={argument}")),
            Err(format!(
                "unsupported archive-bearing linker argument: {argument}"
            ))
        );
    }
}

#[test]
fn generated_windows_platform_floor_is_exactly_once() {
    let mut directives = vec![
        "rustc-link-lib=dylib=ws2_32".to_string(),
        "rustc-link-lib=dylib=secur32".to_string(),
        "rustc-link-lib=dylib=ws2_32".to_string(),
    ];

    complete_generated_platform_directives("windows", &mut directives);

    for required in WINDOWS_REQUIRED_LINK_DIRECTIVES.into_iter().chain([
        "rustc-link-lib=dylib=secur32",
        "rustc-link-lib=dylib=crypt32",
        "rustc-link-lib=dylib=gdi32",
        "rustc-link-lib=dylib=userenv",
        "rustc-link-lib=dylib=mswsock",
    ]) {
        assert_eq!(
            directives
                .iter()
                .filter(|directive| directive.as_str() == required)
                .count(),
            1,
            "generated Windows plans must carry {required} exactly once"
        );
    }
}

/// A Windows prefix shaped like a staged spc v3 embed build: `php8embed.lib`,
/// dependency `.lib`s, the complete header tree, and a staged plan. It is
/// removed when the returned directory drops.
fn windows_prefix(name: &str) -> (TempDir, PathBuf) {
    let root = tempfile::Builder::new()
        .prefix(&format!("ripht-build-contract-windows-{name}-"))
        .tempdir()
        .expect("prefix directory");
    let prefix = root.path().to_path_buf();
    fs::create_dir_all(prefix.join("lib")).expect("lib");
    for (library, bytes) in WINDOWS_ARCHIVES {
        fs::write(prefix.join("lib").join(library), bytes).expect("library");
    }
    for header in REQUIRED_PHP_HEADERS
        .into_iter()
        .chain(WINDOWS_REQUIRED_PHP_HEADERS)
    {
        let path = prefix.join("include/php").join(header);
        fs::create_dir_all(path.parent().expect("header parent")).expect("header directory");
        fs::write(path, b"header").expect("header");
    }
    write_php_config_header(&prefix);
    write_php_version_header(&prefix, "8.5.14");
    write_windows_plan(&prefix, "msvc", windows_directives());
    (root, prefix)
}

const WINDOWS_ARCHIVES: [(&str, &[u8]); 3] = [
    ("php8embed.lib", b"embed"),
    ("libssl.lib", b"ssl"),
    ("zlib_a.lib", b"zlib"),
];

fn windows_directives() -> Vec<String> {
    let mut directives = vec!["rustc-link-search=native={prefix}/lib".to_string()];
    directives.extend(
        WINDOWS_ARCHIVES.map(|(library, _)| format!("rustc-link-arg={{prefix}}/lib/{library}")),
    );
    directives.extend(WINDOWS_REQUIRED_LINK_DIRECTIVES.map(str::to_string));
    directives
}

fn write_windows_plan(prefix: &Path, env: &str, directives: Vec<String>) -> PathBuf {
    let archives = WINDOWS_ARCHIVES
        .iter()
        .map(|(library, _)| {
            serde_json::json!({
                "path": format!("lib/{library}"),
                "sha256": hash(fs::read(prefix.join("lib").join(library)).expect("library bytes")),
            })
        })
        .collect::<Vec<_>>();
    let plan = serde_json::json!({
        "schema_version": LINK_PLAN_SCHEMA_VERSION,
        "target": {"os": "windows", "arch": "x86_64", "env": env},
        "archives": archives,
        "directives": directives,
        "directives_sha256": hash(format!("{}\n", directives.join("\n"))),
        "platform_inputs": {"compiler_sha256": "", "sdk_sha256": ""}
    });
    let path = prefix.join("lib").join(LINK_PLAN);
    fs::write(&path, serde_json::to_vec(&plan).expect("json")).expect("plan");
    path
}
