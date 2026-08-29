use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

#[path = "../build_contract.rs"]
mod build_contract;

#[path = "../link_plan_gen.rs"]
mod link_plan_gen;

use build_contract::{
    cargo_plan, cargo_plan_from_bytes, docs_rs_enabled, fallback_prefixes,
    invalid_prefix_message, missing_prefix_message, propagating_directive,
    sapi_shim_defines, select_php_prefix, validate_php_prefix,
    validate_runtime_prefix, PrefixSelectionError, StaticPhpLinkOwner,
    CONSUMER_LINKS_STATIC_PHP_FEATURE_ENV, LEGACY_LINK_PLAN, LINK_PLAN,
    LINUX_REQUIRED_LINK_DIRECTIVES, MACOS_REQUIRED_LINK_DIRECTIVES,
    PHP_PREFIX_ENV, REQUIRED_PHP_HEADERS,
};
use link_plan_gen::{archive_name, generate, GenerateError};

#[test]
fn schema_five_plan_resolves_only_the_declared_final_prefix() {
    let prefix = prefix("valid");
    let plan = write_plan(&prefix, "macos", "aarch64", None);

    let plan =
        cargo_plan("macos", "aarch64", "", &prefix, &plan).expect("plan");
    assert_eq!(plan.archives, vec![PathBuf::from("lib/libphp.a")]);
    let directives = plan.directives;

    assert!(directives
        .iter()
        .any(|directive| directive == "rustc-link-lib=static:-bundle=php"));
    assert!(!directives
        .iter()
        .any(|directive| directive.starts_with("rustc-link-arg=")
            && directive.ends_with(".a")));
    let _ = fs::remove_dir_all(prefix);
}

#[test]
fn static_php_link_owner_selects_exactly_one_emitter() {
    assert_eq!(
        CONSUMER_LINKS_STATIC_PHP_FEATURE_ENV,
        "CARGO_FEATURE_CONSUMER_LINKS_STATIC_PHP"
    );

    let prefix = prefix("link-owner");
    let plan_path = write_plan(&prefix, "macos", "aarch64", None);
    let plan =
        cargo_plan("macos", "aarch64", "", &prefix, &plan_path).expect("plan");

    let ripht = StaticPhpLinkOwner::from_consumer_feature(false);
    assert_eq!(ripht.metadata_value(), "ripht");
    assert_eq!(ripht.directives(&plan), plan.directives);

    let consumer = StaticPhpLinkOwner::from_consumer_feature(true);
    assert_eq!(consumer.metadata_value(), "consumer");
    assert!(consumer
        .directives(&plan)
        .is_empty());
    assert_eq!(plan.archives, vec![PathBuf::from("lib/libphp.a")]);

    let _ = fs::remove_dir_all(prefix);
}

#[test]
fn linux_sapi_shim_enables_gnu_header_declarations() {
    assert_eq!(sapi_shim_defines("linux"), &["_GNU_SOURCE"]);
    assert!(sapi_shim_defines("macos").is_empty());
}

#[test]
fn schema_five_macos_plan_refuses_missing_platform_link_inputs() {
    let prefix = prefix("missing-macos-platform-inputs");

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

    let _ = fs::remove_dir_all(prefix);
}

#[test]
fn platform_validation_requires_the_target_floor() {
    let prefix = prefix("non-macos-platform-inputs");
    let plan = write_plan(&prefix, "linux", "x86_64", None);
    let output = match cargo_plan("linux", "x86_64", "musl", &prefix, &plan) {
        Ok(output) => output,
        Err(error) => panic!("Linux plan failed: {error}"),
    };

    for macos_only in MACOS_REQUIRED_LINK_DIRECTIVES {
        assert!(!output
            .directives
            .iter()
            .any(|value| value == macos_only));
    }
    assert!(output
        .directives
        .iter()
        .any(|directive| directive
            == "rustc-link-lib=static:+whole-archive,-bundle=php"));
    assert!(output
        .directives
        .iter()
        .any(|directive| directive == "rustc-link-arg=-lstdc++"));

    let _ = fs::remove_dir_all(prefix);
}

#[test]
fn archive_linker_args_become_propagating_link_libs() {
    assert_eq!(
        propagating_directive(
            "rustc-link-arg=-Wl,-force_load,/opt/php/lib/libphp.a".to_string()
        )
        .expect("force_load"),
        "rustc-link-lib=static:+whole-archive,-bundle=php"
    );
    assert_eq!(
        propagating_directive(
            "rustc-link-arg=/opt/php/lib/libclang_rt.osx.a".to_string()
        )
        .expect("plain archive"),
        "rustc-link-lib=static:-bundle=clang_rt.osx"
    );
    assert_eq!(
        propagating_directive(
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
            propagating_directive(directive.to_string()).expect("pass-through"),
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
        assert!(
            propagating_directive(directive.to_string()).is_err(),
            "expected rejection: {directive}"
        );
    }
}

#[test]
fn prefix_messages_name_the_fallbacks_and_the_prefix_contract() {
    let message = missing_prefix_message();
    assert!(message.contains("~/.ripht/php"));
    assert!(message.contains("~/.local/php"));
    assert!(message.contains("/usr/local"));
    assert!(message.contains("Getting a PHP prefix"));
    // What a prefix must carry, not who built it. The message used to say a
    // hand-built prefix "does not satisfy this contract", which stopped being
    // true once the directives became derivable.
    assert!(message.contains("bin/php-config"));
    assert!(message.contains("lib/libphp.a"));

    let invalid = invalid_prefix_message(Path::new("/tmp/bad"));
    assert!(invalid.contains("lib/libphp.a"));
    assert!(
        invalid.contains("optional"),
        "a staged plan is not required: {invalid}"
    );
    assert!(invalid.contains("Getting a PHP prefix"));
}

#[test]
fn schema_five_plan_rejects_target_identity_mismatch() {
    let prefix = prefix("mismatch");
    let plan = write_plan(&prefix, "linux", "x86_64", None);

    assert!(cargo_plan("macos", "aarch64", "", &prefix, &plan).is_err());
    let _ = fs::remove_dir_all(prefix);
}

#[test]
fn schema_five_plan_rejects_symlinked_archives() {
    let prefix = prefix("symlink");
    let outside = prefix
        .parent()
        .expect("parent")
        .join("outside.a");
    fs::write(&outside, b"outside").expect("outside");
    fs::remove_file(prefix.join("lib/libphp.a")).expect("remove archive");
    std::os::unix::fs::symlink(&outside, prefix.join("lib/libphp.a"))
        .expect("symlink");
    let plan = write_plan(&prefix, "macos", "aarch64", None);

    assert!(cargo_plan("macos", "aarch64", "", &prefix, &plan).is_err());
    let _ = fs::remove_dir_all(prefix);
    let _ = fs::remove_file(outside);
}

#[test]
fn schema_five_plan_rejects_tampered_directive_identity() {
    let prefix = prefix("identity");
    let plan = write_plan(&prefix, "macos", "aarch64", Some("0".repeat(64)));

    assert!(cargo_plan("macos", "aarch64", "", &prefix, &plan).is_err());
    let _ = fs::remove_dir_all(prefix);
}

#[test]
fn schema_five_plan_rejects_tampered_final_prefix_archive() {
    let prefix = prefix("archive-identity");
    let plan = write_plan(&prefix, "macos", "aarch64", None);
    fs::write(prefix.join("lib/libphp.a"), b"tampered")
        .expect("tamper archive");

    assert!(cargo_plan("macos", "aarch64", "", &prefix, &plan).is_err());
    let _ = fs::remove_dir_all(prefix);
}

#[test]
fn schema_five_plan_rejects_host_linker_paths() {
    let prefix = prefix("host-path");
    let mut directives =
        vec!["rustc-link-arg=/private/toolchain/libphp.a".to_string()];
    directives.extend(MACOS_REQUIRED_LINK_DIRECTIVES.map(str::to_string));
    let plan = serde_json::json!({
        "schema_version": 5,
        "target": {"os": "macos", "arch": "aarch64", "env": ""},
        "archives": [{"path": "lib/libphp.a", "sha256": hash(b"php")}],
        "directives": directives,
        "directives_sha256": hash("rustc-link-arg=/private/toolchain/libphp.a\n"),
        "platform_inputs": {"compiler_sha256": "", "sdk_sha256": ""}
    });
    let plan_path = prefix
        .join("lib")
        .join(LINK_PLAN);
    fs::write(&plan_path, serde_json::to_vec(&plan).expect("json"))
        .expect("plan");

    assert!(cargo_plan("macos", "aarch64", "", &prefix, &plan_path).is_err());
    let _ = fs::remove_dir_all(prefix);
}

#[test]
fn schema_five_plan_rejects_undeclared_or_escaped_prefix_archives() {
    let prefix = prefix("archive-operands");
    let plan =
        write_directive_plan(&prefix, "rustc-link-arg={prefix}/lib/unlisted.a");

    assert!(cargo_plan("macos", "aarch64", "", &prefix, &plan).is_err());
    let escaped = write_directive_plan(
        &prefix,
        "rustc-link-arg={prefix}escape/lib/libphp.a",
    );
    assert!(cargo_plan("macos", "aarch64", "", &prefix, &escaped).is_err());
    let by_name = write_directive_plan(&prefix, "rustc-link-arg=-lunlisted");
    assert!(cargo_plan("macos", "aarch64", "", &prefix, &by_name).is_err());
    let static_by_name =
        write_directive_plan(&prefix, "rustc-link-lib=static=unlisted");
    assert!(
        cargo_plan("macos", "aarch64", "", &prefix, &static_by_name).is_err()
    );
    let bare_by_name = write_directive_plan(&prefix, "rustc-link-lib=unlisted");
    assert!(cargo_plan("macos", "aarch64", "", &prefix, &bare_by_name).is_err());
    let _ = fs::remove_dir_all(prefix);
}

#[test]
fn prefix_validation_requires_complete_static_php_prefix() {
    let prefix = prefix("validation");
    assert!(validate_php_prefix(&prefix));
    assert!(invalid_prefix_message(&prefix).contains(PHP_PREFIX_ENV));
    assert_eq!(LINK_PLAN, "ripht-link-plan.json");
    assert_eq!(LEGACY_LINK_PLAN, "consumer-link-plan.json");
    assert!(docs_rs_enabled(Some("1")));
    assert!(missing_prefix_message().contains(LINK_PLAN));

    // A prefix without any staged plan is complete. The directives come from
    // bin/php-config, so requiring the file would reject prefixes that link.
    write_php_config(&prefix, "-lz");
    fs::remove_file(
        prefix
            .join("lib")
            .join(LINK_PLAN),
    )
    .expect("remove plan");
    assert!(
        validate_php_prefix(&prefix),
        "a prefix with no staged link plan must still be usable"
    );
    assert_eq!(
        fallback_prefixes("/tmp/ripht")[0],
        PathBuf::from("/tmp/ripht/.ripht/php")
    );
    let _ = fs::remove_dir_all(prefix);
}

#[test]
fn fallback_selection_skips_incomplete_prefixes() {
    let incomplete = prefix("fallback-incomplete");
    // Incomplete means missing what the crate links against. A missing link
    // plan no longer qualifies — that file is optional.
    fs::remove_file(incomplete.join("lib/libphp.a")).expect("remove libphp.a");
    let complete = prefix("fallback-complete");

    let selected =
        select_php_prefix(None, &[incomplete.clone(), complete.clone()])
            .expect("complete fallback");

    assert_eq!(selected, complete);
    let _ = fs::remove_dir_all(incomplete);
    let _ = fs::remove_dir_all(complete);
}

#[test]
fn explicit_incomplete_prefix_fails_without_trying_fallbacks() {
    let explicit = prefix("explicit-incomplete");
    fs::remove_dir_all(explicit.join("include")).expect("remove headers");
    let fallback = prefix("explicit-fallback");

    let error =
        select_php_prefix(Some(&explicit), std::slice::from_ref(&fallback))
            .expect_err("invalid explicit prefix");

    assert_eq!(
        error,
        PrefixSelectionError::ExplicitInvalid(explicit.clone())
    );
    let _ = fs::remove_dir_all(explicit);
    let _ = fs::remove_dir_all(fallback);
}

#[test]
fn prefix_validation_requires_usable_headers() {
    let prefix = prefix("validation-contract");

    // A schema-3 plan is still refused — by the validator that reads it. It no
    // longer makes the *prefix* unusable, because the plan is optional and a
    // prefix carrying a bad one can simply have it ignored. Those are different
    // failures and this test used to conflate them.
    let plan = prefix
        .join("lib")
        .join(LINK_PLAN);
    fs::write(&plan, serde_json::json!({"schema_version": 3}).to_string())
        .expect("write old plan");
    assert!(
        cargo_plan("macos", "aarch64", "", &prefix, &plan).is_err(),
        "a schema-3 plan must be refused when it is read"
    );
    assert!(
        validate_php_prefix(&prefix),
        "a bad staged plan does not make the prefix itself unusable"
    );

    // Every required header, one at a time — so a header added to the contract
    // is automatically covered here, and one the shim needs but the contract
    // omits cannot pass by being untested.
    for header in REQUIRED_PHP_HEADERS {
        write_plan(&prefix, "macos", "aarch64", None);
        let path = prefix
            .join("include/php")
            .join(header);
        fs::remove_file(&path).expect("remove header");
        assert!(
            !validate_php_prefix(&prefix),
            "a prefix missing {header} must be refused by the contract, \
             not by the C compiler halfway through the build"
        );
        fs::write(&path, b"header").expect("restore header");
    }

    let _ = fs::remove_dir_all(prefix);
}

#[test]
fn prefix_without_a_plan_or_php_config_is_refused() {
    let prefix = prefix("no-directive-source");
    fs::remove_file(
        prefix
            .join("lib")
            .join(LINK_PLAN),
    )
    .expect("remove plan");

    // Accepting this prefix defers the same rejection to the build, past the
    // point where another fallback could have been tried — and past the point
    // where a host has already handed it to a worker.
    assert!(
        !validate_php_prefix(&prefix),
        "a prefix with neither a staged plan nor bin/php-config carries no \
         linker directives and no way to derive them"
    );
    let error = validate_runtime_prefix(&prefix, "macos", "aarch64", "")
        .expect_err("runtime validation must refuse it too");
    assert!(
        error.contains("bin/php-config"),
        "the refusal must name what is missing: {error}"
    );

    write_php_config(&prefix, "-lz");

    assert!(validate_php_prefix(&prefix));
    validate_runtime_prefix(&prefix, "macos", "aarch64", "")
        .expect("bin/php-config is enough to derive directives from");
    let _ = fs::remove_dir_all(prefix);
}

#[test]
fn generation_refuses_a_php_config_naming_no_libraries() {
    let prefix = prefix("empty-libs");
    write_php_config(&prefix, "");
    // The empty library list is the only thing wrong with this prefix, so a
    // plan comes back rather than a different refusal.
    fs::write(prefix.join("lib/libclang_rt.osx.a"), b"builtins")
        .expect("compiler-rt archive");

    // The search path and the force-load of libphp.a are structural, so a plan
    // derived from nothing still carries two directives and passes the
    // contract, failing instead at link time on undefined symbols.
    let error = generate("macos", "aarch64", "", &prefix)
        .expect_err("empty --libs must be refused");

    assert!(
        matches!(&error, GenerateError::NoLibs(_)),
        "expected a refusal naming the prefix: {error}"
    );
    assert!(error
        .to_string()
        .contains(&prefix.display().to_string()));
    let _ = fs::remove_dir_all(prefix);
}

#[test]
fn generation_places_required_macos_link_inputs_before_compiler_rt() {
    let prefix = prefix("generated-macos-platform-inputs");
    write_php_config(&prefix, "-lz -lstdc++");
    fs::write(prefix.join("lib/libclang_rt.osx.a"), b"builtins")
        .expect("compiler-rt archive");

    let generated = generate("macos", "aarch64", "", &prefix)
        .expect("fresh-prefix plan generation");
    let parsed: serde_json::Value =
        serde_json::from_slice(&generated).expect("generated plan JSON");
    let directives = parsed["directives"]
        .as_array()
        .expect("directives array")
        .iter()
        .map(|value| {
            value
                .as_str()
                .expect("directive string")
        })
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

    let _ = fs::remove_dir_all(prefix);
}

#[test]
fn generation_refuses_absent_or_ambiguous_compiler_rt() {
    let prefix = prefix("compiler-rt");
    write_php_config(&prefix, "-lz");

    let error = generate("macos", "aarch64", "", &prefix)
        .expect_err("a prefix with no compiler-rt must be refused");
    assert!(
        matches!(&error, GenerateError::CompilerRt { found: 0 }),
        "expected a refusal naming the count: {error}"
    );

    for name in ["libclang_rt.osx.a", "libclang_rt.profile_osx.a"] {
        fs::write(prefix.join("lib").join(name), b"builtins")
            .expect("compiler-rt archive");
    }

    let error = generate("macos", "aarch64", "", &prefix)
        .expect_err("two compiler-rt archives leave nothing to choose on");
    assert!(
        matches!(&error, GenerateError::CompilerRt { found: 2 }),
        "expected a refusal naming the count: {error}"
    );

    fs::remove_file(prefix.join("lib/libclang_rt.profile_osx.a"))
        .expect("remove the second archive");
    generate("macos", "aarch64", "", &prefix)
        .expect("exactly one compiler-rt archive is the answerable case");
    let _ = fs::remove_dir_all(prefix);
}

#[test]
fn an_archive_whose_name_will_not_decode_is_refused() {
    use std::os::unix::ffi::OsStrExt;

    let error = archive_name(OsStr::from_bytes(b"libz\xff.a"))
        .expect_err("an undecodable archive name must be refused");
    assert!(
        error
            .to_string()
            .contains("libz"),
        "the refusal must name the entry: {error}"
    );

    assert_eq!(
        archive_name(OsStr::new("libphp.a")).expect("plain archive"),
        Some("libphp.a".to_string())
    );
    // Not this module's business, so its name never has to decode.
    assert_eq!(
        archive_name(OsStr::from_bytes(b"libz\xff.dylib"))
            .expect("not an archive"),
        None
    );
}

#[test]
fn plan_accepts_declared_source_identity() {
    let prefix = prefix("source-identity");
    let plan = write_source_plan(
        &prefix,
        serde_json::json!({
            "php_version": "8.5.9",
            "php_tarball": "php-8.5.9.tar.xz",
            "php_tarball_hash": "2e30a7fe5679de1acb776915247bc4bfdf79ef0b",
            "patched_files_sha256": hash(b"patched sources"),
        }),
    );

    cargo_plan("macos", "aarch64", "", &prefix, &plan)
        .expect("plan with source identity");
    let _ = fs::remove_dir_all(prefix);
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
        let prefix = prefix(&format!("source-identity-invalid-{index}"));
        let plan = write_source_plan(&prefix, source);
        assert!(
            cargo_plan("macos", "aarch64", "", &prefix, &plan).is_err(),
            "case {index} should be rejected"
        );
        let _ = fs::remove_dir_all(prefix);
    }
}

fn write_source_plan(
    prefix: &Path,
    source_inputs: serde_json::Value,
) -> PathBuf {
    let mut directives = vec![
        "rustc-link-search=native={prefix}/lib".to_string(),
        "rustc-link-arg={prefix}/lib/libphp.a".to_string(),
    ];
    directives.extend(MACOS_REQUIRED_LINK_DIRECTIVES.map(str::to_string));
    let plan = serde_json::json!({
        "schema_version": 5,
        "target": {"os": "macos", "arch": "aarch64", "env": ""},
        "archives": [{"path": "lib/libphp.a", "sha256": hash(b"php")}],
        "directives": directives,
        "directives_sha256": hash(format!("{}\n", directives.join("\n"))),
        "platform_inputs": {"compiler_sha256": "", "sdk_sha256": ""},
        "source_inputs": source_inputs,
    });
    let path = prefix
        .join("lib")
        .join(LINK_PLAN);
    fs::write(&path, serde_json::to_vec(&plan).expect("json")).expect("plan");
    path
}

fn prefix(name: &str) -> PathBuf {
    let prefix = std::env::temp_dir().join(format!(
        "ripht-build-contract-{}-{name}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&prefix);
    fs::create_dir_all(prefix.join("lib")).expect("lib");
    fs::write(prefix.join("lib/libphp.a"), b"php").expect("archive");
    // Sourced from the contract, never restated. A hardcoded copy here is how
    // `Zend/zend_observer.h` came to be included by the shim while the contract
    // did not require it: every fixture kept passing.
    for header in REQUIRED_PHP_HEADERS {
        let path = prefix
            .join("include/php")
            .join(header);
        fs::create_dir_all(
            path.parent()
                .expect("header parent"),
        )
        .expect("header directory");
        fs::write(path, b"header").expect("header");
    }
    write_plan(&prefix, "macos", "aarch64", None);
    prefix
}

/// A `bin/php-config` whose `--libs` prints `libs`.
fn write_php_config(prefix: &Path, libs: &str) {
    use std::os::unix::fs::PermissionsExt;

    let bin = prefix.join("bin");
    fs::create_dir_all(&bin).expect("bin");

    let path = bin.join("php-config");
    fs::write(&path, format!("#!/bin/sh\necho '{libs}'\n"))
        .expect("php-config");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
        .expect("php-config mode");
}

fn write_plan(
    prefix: &Path,
    os: &str,
    arch: &str,
    identity: Option<String>,
) -> PathBuf {
    let mut directives =
        vec!["rustc-link-search=native={prefix}/lib".to_string()];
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
    let directive_hash = identity
        .unwrap_or_else(|| hash(format!("{}\n", directives.join("\n"))));
    let plan = serde_json::json!({
        "schema_version": 5,
        "target": {"os": os, "arch": arch, "env": if os == "linux" { "musl" } else { "" }},
        "archives": [{"path": "lib/libphp.a", "sha256": hash(b"php")}],
        "directives": directives,
        "directives_sha256": directive_hash,
        "platform_inputs": {"compiler_sha256": "", "sdk_sha256": ""}
    });
    let path = prefix
        .join("lib")
        .join(LINK_PLAN);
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

fn write_macos_directives_plan(
    prefix: &Path,
    directives: Vec<String>,
) -> PathBuf {
    let plan = serde_json::json!({
        "schema_version": 5,
        "target": {"os": "macos", "arch": "aarch64", "env": ""},
        "archives": [{"path": "lib/libphp.a", "sha256": hash(b"php")}],
        "directives": directives,
        "directives_sha256": hash(format!("{}\n", directives.join("\n"))),
        "platform_inputs": {"compiler_sha256": "", "sdk_sha256": ""}
    });
    let path = prefix
        .join("lib")
        .join(LINK_PLAN);
    fs::write(&path, serde_json::to_vec(&plan).expect("json")).expect("plan");
    path
}

fn hash(value: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(value.as_ref()))
}
