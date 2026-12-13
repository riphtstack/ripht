//! Build script for ripht-php-sapi crate.
//!
//! This crate statically links PHP's embed SAPI library (`libphp.a`, or
//! `php8embed.lib` on Windows).
//!
//! # PHP Discovery
//!
//! The build expects a PHP installation prefix (build root) that contains:
//! - `lib/libphp.a` (PHP embed SAPI built as static library); on Windows
//!   `lib/php8embed.lib`
//! - `include/php/` (PHP headers for FFI validation)
//!
//! macOS derives linker inputs from the prefix's own `bin/php-config` when no
//! plan is staged. Linux and Windows require a staged schema-5 link plan.
//! Windows supports the MSVC target environment only, built with
//! `-C target-feature=+crt-static`.
//!
//! Configure which PHP build to use via environment variables:
//! - `RIPHT_PHP_SAPI_PREFIX` - Path to PHP build root; wins over any selector
//! - `RIPHT_PHP_VERSION` - `8.4` links `~/.ripht/php84` and `8.6` links
//!   `~/.ripht/php86`, failing when that prefix is unusable; `8.5` or unset
//!   searches the fallbacks below; any other value fails
//!
//! Every prefix must declare a supported PHP release (8.4, 8.5 or 8.6) at or
//! above its branch's security floor (`PHP_SECURITY_FLOOR` in
//! `ripht-runtime-manifest`), built non-thread-safe.
//!
//! If neither names a prefix, the build script checks these fallback locations
//! (`HOME` is `%USERPROFILE%` on a Windows host that leaves `HOME` unset):
//! - `~/.ripht/php` (project-recommended location)
//! - `~/.local/php` (common user install location)
//! - `/usr/local` (system location)
//!
//! The first fallback the contract accepts is linked. A refused fallback is
//! skipped, and when none is accepted the build fails listing each one with its
//! reason. A fallback whose `bin/php-config` does not run to completion fails
//! the build there, so a later fallback holding another PHP is never linked in
//! its place.
//!
//! # Link ownership
//!
//! `RIPHT_PHP_SAPI_LINK_OWNER` names who emits the validated link plan:
//! - `ripht` or unset - this build script emits it
//! - `consumer` - the final binary's build script emits it; this crate still
//!   builds and links its SAPI shim
//!
//! Any other value fails the build. The choice is published to dependents as
//! `DEP_PHP_LINK_OWNER`.
//!
//! # Where a prefix comes from
//!
//! Anything that produces an ordinary PHP install layout: `static-php-cli`, a
//! build tool wrapping it, or `./configure --enable-embed=static` by hand. This
//! script asks only for `lib/libphp.a`, the archives beside it, `include/php/`
//! and the target's required link-plan source.
//!
//! # Documentation Builds
//!
//! When `DOCS_RS` is set (docs.rs builds), this script skips all PHP discovery/linking.
//!
//! # Layout validation
//!
//! A bindgen failure is a warning by default, because layout validation needs
//! libclang. `RIPHT_REQUIRE_BINDGEN=1` makes it fatal, for builds whose proof
//! depends on the generated layouts.

use std::env;
use std::path::{Path, PathBuf};

use ripht_runtime_manifest::cargo_selection::{
    self as selection, managed_php_prefix,
};
use ripht_runtime_manifest::{
    LINK_OWNER_ENV, LINK_PLAN, LinkPlanInput, PHP_8_5_VERSION_ID,
    PHP_8_6_VERSION_ID, PHP_CONFIG, PHP_PREFIX_ENV, PHP_VERSION_ENV,
    PHP_VERSION_HEADER, PhpPrefix, PrefixSelectionError, PrefixValidationError,
    StaticPhpLinkOwner, check_prefix_release, derive_link_plan,
    docs_rs_enabled, invalid_prefix_message, libphp_archives_cli_sapi,
    missing_prefix_message, php_include_dir, php_static_library,
    php_version_id, prefix_candidates, query_libs, sapi_shim_defines,
    select_php_prefix, selected_prefix_message, windows_crt_static_required,
};

/// The most nodes one request's trace can hold.
///
/// Defined here so the C tracer and the Rust surface cannot disagree: C
/// receives it as a `-D`, Rust as a generated constant. A second copy anywhere
/// is a second policy waiting to drift from this one.
const MAX_TRACE_NODES: u32 = 65_536;
const TRACER_TEST_HOOKS_FEATURE_ENV: &str = "CARGO_FEATURE_TRACER_TEST_HOOKS";
const ENGINE_TEST_HOOKS_FEATURE_ENV: &str = "CARGO_FEATURE_ENGINE_TEST_HOOKS";
const REQUIRE_BINDGEN_ENV: &str = "RIPHT_REQUIRE_BINDGEN";

/// C sources compiled into the SAPI shim archive.
///
/// Tracked files, not a string literal in this script: a raw string delimited
/// by `r#"` terminates on the byte sequence `"#`, so a C string or `#pragma`
/// containing it would silently close the literal and surface as a Rust syntax
/// error a hundred lines later. Tracked files also give per-file rebuild
/// granularity — touching one shim function does not rerun the link plan's
/// archive hashing — and let clang tooling see the sources.
const SHIM_SOURCES: [&str; 6] = [
    "csrc/ripht_sapi_shim.c",
    "csrc/ripht_bailout.c",
    "csrc/ripht_cli.c",
    "csrc/ripht_module.c",
    "csrc/ripht_throw.c",
    "csrc/ripht_tracer.c",
];

fn main() {
    // Written before the docs.rs early return: the crate must compile without
    // a PHP prefix, and this constant is part of its source.
    std::fs::write(
        PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"))
            .join("trace_limits.rs"),
        format!("pub(crate) const MAX_TRACE_NODES: u32 = {MAX_TRACE_NODES};\n"),
    )
    .expect("write trace limits");
    // Written before the docs.rs early return too: a docs build links no PHP, so
    // its value is 0, and a consumer's version assert fails visibly there.
    write_php_version(0, "");

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed={PHP_PREFIX_ENV}");
    println!("cargo:rerun-if-env-changed={PHP_VERSION_ENV}");
    for input in [
        selection::BUILD_ENV,
        selection::PROJECT_ENV,
        selection::STORE_ENV,
        selection::HOME_ENV,
        "HOME",
        "USERPROFILE",
    ] {
        println!("cargo:rerun-if-env-changed={input}");
    }
    println!("cargo:rerun-if-env-changed={LINK_OWNER_ENV}");
    println!("cargo:rerun-if-env-changed=DOCS_RS");
    println!("cargo:rerun-if-env-changed=CC");
    println!("cargo:rerun-if-env-changed={TRACER_TEST_HOOKS_FEATURE_ENV}");
    println!("cargo:rerun-if-env-changed={ENGINE_TEST_HOOKS_FEATURE_ENV}");
    println!("cargo:rerun-if-env-changed={REQUIRE_BINDGEN_ENV}");
    println!("cargo:rustc-check-cfg=cfg(bindgen_available)");
    println!("cargo:rustc-check-cfg=cfg(php_linked)");
    println!("cargo:rustc-check-cfg=cfg(php_8_5)");
    println!("cargo:rustc-check-cfg=cfg(php_8_6)");
    println!("cargo:rustc-check-cfg=cfg(libphp_cli_sapi)");

    // A non-UTF-8 value decodes lossily, so it can match neither name.
    let link_owner = StaticPhpLinkOwner::from_env_value(
        env::var_os(LINK_OWNER_ENV)
            .map(|value| {
                value
                    .to_string_lossy()
                    .into_owned()
            })
            .as_deref(),
    )
    .unwrap_or_else(|error| panic!("{error}"));
    println!("cargo::metadata=link_owner={}", link_owner.metadata_value());

    if docs_rs_enabled(
        env::var("DOCS_RS")
            .ok()
            .as_deref(),
    ) {
        println!("cargo:warning=Building docs - skipping PHP linking");
        return;
    }

    println!("cargo:rustc-cfg=php_linked");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os == "windows" {
        require_windows_msvc_static_crt(&target_env);
    }
    let prefix = find_php_prefix(&target_os, &target_arch, &target_env);

    println!("Using PHP prefix: {}", prefix.path().display());

    let lib_dir = prefix.path().join("lib");
    if lib_dir.exists() {
        println!("cargo:rustc-link-search=native={}", lib_dir.display());
    }

    println!(
        "cargo:rerun-if-changed={}",
        lib_dir
            .join(LINK_PLAN)
            .display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        prefix
            .path()
            .join(PHP_CONFIG)
            .display()
    );
    let library = php_static_library(&target_os);
    let library_path = prefix.path().join(library);
    if !library_path.exists() {
        panic!(
            "ripht-php-sapi requires static linking but {library} was not found at: {}\n\
             Set {PHP_PREFIX_ENV} to a PHP prefix containing {library} (embed SAPI built as static).",
            library_path.display()
        );
    }

    println!("Linking against: {}", library_path.display());

    emit_link_plan(&prefix, link_owner, &target_os, &target_arch, &target_env);

    emit_php_version_cfg(prefix.path());
    compile_sapi_shim(prefix.path());
    generate_bindgen_validation(prefix.path(), &target_os);
}

/// Refuses a Windows target other than MSVC with the static CRT, before any
/// prefix is read.
fn require_windows_msvc_static_crt(target_env: &str) {
    if target_env != "msvc" {
        panic!(
            "RIPHT_STATIC_PHP_TARGET_UNSUPPORTED: static PHP linking on Windows \
             supports the msvc target environment only, not windows-{target_env}"
        );
    }
    let features = env::var("CARGO_CFG_TARGET_FEATURE").unwrap_or_default();
    if let Err(error) = windows_crt_static_required(&features) {
        panic!("{error}");
    }
}

/// Emits `cfg(php_8_5)` and `cfg(php_8_6)` for the prefix's PHP branch, so the
/// hand-declared layouts in `sapi/ffi.rs` follow the headers being linked, and
/// refuses a PHP release below its branch's security floor or built thread-safe.
///
/// Every PHP prefix ships `main/php_version.h`. A prefix whose header is missing
/// or declares no `PHP_VERSION_ID` fails the build: choosing a layout without it
/// could misread `sapi_globals` at run time.
fn emit_php_version_cfg(prefix: &Path) {
    if let Some(include_dir) = php_include_dir(prefix) {
        println!(
            "cargo:rerun-if-changed={}",
            include_dir
                .join(PHP_VERSION_HEADER)
                .display()
        );
    }

    let Some(version_id) = php_version_id(prefix) else {
        panic!(
            "RIPHT_PHP_VERSION_UNREADABLE: {} has no readable PHP_VERSION_ID in include/php/{}",
            prefix.display(),
            PHP_VERSION_HEADER
        );
    };

    let release = check_prefix_release(
        prefix,
        &["main/php_config.h", "main/config.w32.h"],
    )
    .unwrap_or_else(|error| panic!("{error}"));

    if version_id >= PHP_8_5_VERSION_ID {
        println!("cargo:rustc-cfg=php_8_5");
    }
    if version_id >= PHP_8_6_VERSION_ID {
        println!("cargo:rustc-cfg=php_8_6");
    }

    write_php_version(version_id, &release.to_string());
}

/// Writes the linked prefix's `PHP_VERSION_ID` and `PHP_VERSION` as the
/// crate's constants.
fn write_php_version(version_id: u32, version: &str) {
    std::fs::write(
        PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"))
            .join("php_version.rs"),
        format!(
            "pub(crate) const LINKED: u32 = {version_id};\npub(crate) const LINKED_VERSION: &str = {version:?};\n"
        ),
    )
    .expect("write the PHP version");
}

fn find_php_prefix(
    target_os: &str,
    target_arch: &str,
    target_env: &str,
) -> PhpPrefix {
    let explicit = env::var_os(PHP_PREFIX_ENV).map(PathBuf::from);
    let home = env::var("HOME")
        .ok()
        .or_else(|| {
            cfg!(windows)
                .then(|| env::var("USERPROFILE").ok())
                .flatten()
        });
    let explicit = explicit.or_else(|| {
        managed_php_prefix(
            home.as_deref().map(Path::new),
            |name| env::var_os(name),
            |path| {
                println!("cargo:rerun-if-changed={}", path.display());
            },
        )
        .unwrap_or_else(|error| panic!("{error}"))
        .map(|selection| selection.prefix)
    });
    let version = env::var_os(PHP_VERSION_ENV).map(|value| {
        value
            .to_string_lossy()
            .into_owned()
    });
    let candidates = prefix_candidates(
        home.as_deref(),
        version.as_deref(),
        explicit.as_deref(),
    )
    .unwrap_or_else(|error| panic!("{error}"));

    match select_php_prefix(
        target_os,
        target_arch,
        target_env,
        &candidates,
        query_libs,
    ) {
        Ok(prefix) => prefix,
        Err(PrefixSelectionError::ExplicitInvalid { prefix, cause }) => {
            if matches!(
                &cause,
                PrefixValidationError::InvalidDerivedLinkPlan(_)
                    | PrefixValidationError::InvalidLinkPlan { .. }
                    | PrefixValidationError::UnsupportedLinkPlanSchema { .. }
            ) {
                panic!("{cause}");
            }
            panic!(
                "{}\nCause: {cause}",
                invalid_prefix_message(&prefix, target_os)
            );
        }
        Err(PrefixSelectionError::SelectedInvalid {
            version,
            prefix,
            cause,
        }) => {
            panic!(
                "{}\nCause: {cause}",
                selected_prefix_message(version, &prefix, target_os)
            );
        }
        Err(PrefixSelectionError::FallbackUnverified { prefix, cause }) => {
            panic!(
                "Fallback PHP prefix {} could not be verified, so no later \
                 fallback is tried in its place. Set {PHP_PREFIX_ENV} to choose \
                 a prefix.\nCause: {cause}",
                prefix.display()
            );
        }
        Err(PrefixSelectionError::NoUsableFallback { rejected }) => {
            let rejected = rejected
                .iter()
                .map(|(prefix, cause)| {
                    format!("\n- {}: {cause}", prefix.display())
                })
                .collect::<String>();
            panic!(
                "{}\n\nRejected:{rejected}",
                missing_prefix_message(target_os)
            );
        }
        Err(PrefixSelectionError::UnsupportedTarget(target)) => {
            panic!(
                "RIPHT_STATIC_PHP_TARGET_UNSUPPORTED: static PHP linking is \
                 supported on macos, linux and windows (msvc only), not {target}"
            );
        }
        Err(error) => panic!("{error:?}"),
    }
}

/// Resolves the link plan and emits it to Cargo.
///
/// macOS derives when no plan is staged and cross-checks a staged plan. The
/// cross-check only warns, and the staged plan stays in use:
/// `RIPHT_LINK_PLAN_CROSS_CHECK_UNAVAILABLE` when `php-config` cannot be
/// queried, `RIPHT_LINK_PLAN_DERIVED_INVALID` when its output derives no valid
/// plan, `RIPHT_LINK_PLAN_DIVERGENCE` when the derived plan differs. Linux only
/// validates its staged plan; the macOS generator is unreachable there.
fn emit_link_plan(
    prefix: &PhpPrefix,
    link_owner: StaticPhpLinkOwner,
    target_os: &str,
    target_arch: &str,
    target_env: &str,
) {
    if let LinkPlanInput::Staged(staged) = prefix.input()
        && target_os == "macos"
    {
        let staged = staged.path().display();
        match derive_link_plan(
            prefix.path(),
            target_os,
            target_arch,
            target_env,
            query_libs,
        ) {
            Ok(derived) if derived.directives == prefix.plan().directives => {}
            Ok(derived) => println!(
                "cargo:warning=RIPHT_LINK_PLAN_DIVERGENCE: the link plan \
                 derived from the prefix differs from the one staged at \
                 {staged} ({} directives against {}); the staged plan is in use",
                derived.directives.len(),
                prefix.plan().directives.len()
            ),
            Err(error @ PrefixValidationError::PhpConfigUnavailable(_)) => {
                println!(
                    "cargo:warning=RIPHT_LINK_PLAN_CROSS_CHECK_UNAVAILABLE: the \
                     link plan staged at {staged} is in use; deriving one from \
                     the prefix failed: {error}"
                )
            }
            Err(error) => println!(
                "cargo:warning=RIPHT_LINK_PLAN_DERIVED_INVALID: the link plan \
                 derived from the prefix does not satisfy the contract: \
                 {error}; the plan staged at {staged} is in use"
            ),
        }
    }

    for archive in &prefix.plan().archives {
        println!(
            "cargo:rerun-if-changed={}",
            prefix
                .path()
                .join(archive)
                .display()
        );
    }
    for directive in link_owner.directives(prefix.plan()) {
        println!("cargo:{directive}");
    }
}

fn compile_sapi_shim(php_prefix: &Path) {
    let Some(include_dir) = php_include_dir(php_prefix) else {
        panic!(
            "RIPHT_SAPI_SHIM_REQUIRED: PHP headers not found under {} (include/php/ or php/ with main/SAPI.h).\n\
             The SAPI shim is mandatory for linking; a prefix without headers cannot build this crate.\n\
             Docs-only builds set DOCS_RS=1, which skips PHP discovery entirely.",
            php_prefix.display()
        );
    };

    // Sources are listed explicitly rather than globbed, so a stray `.c` landing
    // in `csrc/` cannot join the build in silence.
    for source in SHIM_SOURCES {
        println!("cargo:rerun-if-changed={source}");
    }
    println!("cargo:rerun-if-changed=csrc/ripht_tracer.h");
    println!("cargo:rerun-if-changed=csrc/ripht_bailout.h");
    println!("cargo:rerun-if-changed=csrc/vendor");

    let mut build = cc::Build::new();
    for source in SHIM_SOURCES {
        build.file(source);
    }
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    for define in sapi_shim_defines(&target_os) {
        build.define(define, None);
    }
    // Such a libphp defines php-cli's shell callbacks itself; a second
    // definition would not link.
    if target_os != "windows"
        && libphp_archives_cli_sapi(php_prefix).unwrap_or_else(|error| {
            panic!("RIPHT_STATIC_PHP_ARCHIVE_UNREADABLE: {error}")
        })
    {
        build.define("RIPHT_LIBPHP_HAS_CLI_SAPI", None);
        // Its php_cli.o also exports the callbacks, so every binary linking
        // it has the shell.
        println!("cargo:rustc-cfg=libphp_cli_sapi");
    }
    if env::var_os(ENGINE_TEST_HOOKS_FEATURE_ENV).is_some() {
        build.define("RIPHT_ENGINE_TEST_HOOKS", None);
    }
    if env::var_os(TRACER_TEST_HOOKS_FEATURE_ENV).is_some() {
        build.define("RIPHT_TRACER_TEST_HOOKS", None);
    }
    build.include("csrc");
    // The module entry reports this through `phpinfo()`, so it is sourced from
    // the crate version rather than restated in C where the two could drift.
    let version = env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION");
    build
        .define("RIPHT_VERSION", format!("\"{version}\"").as_str())
        .define(
            "RT_MAX_NODES",
            MAX_TRACE_NODES
                .to_string()
                .as_str(),
        )
        .include(&include_dir)
        .include(include_dir.join("main"))
        .include(include_dir.join("Zend"))
        .include(include_dir.join("TSRM"))
        .compile("ripht_sapi_shim");
}

fn generate_bindgen_validation(php_prefix: &Path, target_os: &str) {
    use std::fs;

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let output_path = out_dir.join("bindgen_validation.rs");

    let Some(include_dir) = php_include_dir(php_prefix) else {
        if bindgen_required() {
            panic!(
                "{REQUIRE_BINDGEN_ENV}=1: PHP headers not found under {}",
                php_prefix.display()
            );
        }
        println!(
            "cargo:warning=PHP SAPI.h not found, writing stub bindgen_validation.rs"
        );
        fs::write(
            &output_path,
            "// Bindgen validation skipped - PHP headers not available\n",
        )
        .expect("Failed to write stub bindgen file");
        return;
    };

    let sapi_header = include_dir
        .join("main")
        .join("SAPI.h");
    let main_include = include_dir.join("main");
    let zend_include = include_dir.join("Zend");
    let tsrm_include = include_dir.join("TSRM");

    let php_header = include_dir
        .join("main")
        .join("php.h");
    let php_main_header = include_dir
        .join("main")
        .join("php_main.h");
    let wrapper_content = format!(
        r#"
#include "{}"
#include "{}"
#include "{}"
"#,
        php_header.display(),
        sapi_header.display(),
        php_main_header.display()
    );

    let bindings = generate_catching_panic(|| {
        bindgen::Builder::default()
            .header_contents("bindgen_wrapper.h", &wrapper_content)
            .clang_arg(format!("-I{}", main_include.display()))
            .clang_arg(format!("-I{}", zend_include.display()))
            .clang_arg(format!("-I{}", tsrm_include.display()))
            .clang_arg(format!("-I{}", include_dir.display()))
            .clang_args(
                sapi_shim_defines(target_os)
                    .iter()
                    .map(|define| format!("-D{define}")),
            )
            .allowlist_type("_sapi_globals_struct")
            .allowlist_type("_sapi_module_struct")
            .allowlist_type("sapi_request_info")
            .allowlist_type("_sapi_headers_struct")
            .allowlist_type("sapi_header_struct")
            .allowlist_type("_zend_llist")
            .allowlist_type("_zend_llist_element")
            .allowlist_type("_sapi_request_parse_body_context")
            .allowlist_type("_zend_function_entry")
            .allowlist_function("php_execute_script")
            .opaque_type("_zval_struct")
            .opaque_type("_zend_array")
            .opaque_type("_zend_object")
            .opaque_type("_zend_string")
            .opaque_type("_zend_class_entry")
            .opaque_type("_zend_fcall_info_cache")
            .opaque_type("_zend_function")
            .opaque_type("_zend_execute_data")
            .opaque_type("_zend_internal_arg_info")
            .opaque_type("_zend_module_entry")
            .opaque_type("_php_stream")
            .opaque_type("_sapi_post_entry")
            .derive_debug(true)
            .derive_default(false)
            .layout_tests(false)
            .generate_comments(false)
            .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
            .generate()
    });

    match bindings {
        Ok(b) => {
            b.write_to_file(&output_path)
                .expect("Failed to write bindgen validation output");
            println!(
                "Generated bindgen validation at {}",
                output_path.display()
            );
            println!("cargo:rustc-cfg=bindgen_available");
        }
        Err(e) => {
            if bindgen_required() {
                panic!(
                    "{REQUIRE_BINDGEN_ENV}=1: bindgen generation failed: {e}"
                );
            }
            println!("cargo:warning=Bindgen generation failed: {}", e);
            fs::write(
                &output_path,
                "// Bindgen generation failed - see build warnings\n",
            )
            .expect("Failed to write error stub");
        }
    }
}

/// Runs bindgen and reports a panic inside it as an error.
///
/// With its default `runtime` feature, bindgen panics instead of returning
/// `Err` when libclang cannot be loaded, so a host without LLVM would fail the
/// build even though layout validation is optional. The default panic hook is
/// swapped out for the call so the expected panic does not print a
/// backtrace notice; its message is returned and reaches the build warning.
fn generate_catching_panic(
    generate: impl FnOnce() -> Result<bindgen::Bindings, bindgen::BindgenError>,
) -> Result<bindgen::Bindings, String> {
    use std::panic::{self, AssertUnwindSafe};

    let default_hook = panic::take_hook();
    panic::set_hook(Box::new(|_| {}));
    // AssertUnwindSafe is sound here: after a caught panic, nothing the
    // closure touched is observed again. The builder is consumed by the call,
    // and the only follow-up is writing the stub file or failing the build.
    let outcome = panic::catch_unwind(AssertUnwindSafe(generate));
    panic::set_hook(default_hook);

    match outcome {
        Ok(result) => result.map_err(|error| error.to_string()),
        Err(payload) => Err(payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| {
                payload
                    .downcast_ref::<&str>()
                    .copied()
            })
            .unwrap_or("bindgen panicked")
            .to_owned()),
    }
}

/// Whether a bindgen failure fails the build instead of warning.
fn bindgen_required() -> bool {
    env::var(REQUIRE_BINDGEN_ENV).is_ok_and(|value| value == "1")
}
