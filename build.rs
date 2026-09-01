//! Build script for ripht-php-sapi crate.
//!
//! This crate statically links PHP's embed SAPI library (`libphp.a`).
//!
//! # PHP Discovery
//!
//! The build expects a PHP installation prefix (build root) that contains:
//! - `lib/libphp.a` (PHP embed SAPI built as static library)
//! - `include/php/` (PHP headers for FFI validation)
//!
//! macOS derives linker inputs from the prefix's own `bin/php-config` when no
//! plan is staged. Linux requires a staged schema-5 link plan.
//!
//! Configure which PHP build to use via environment variables:
//! - `RIPHT_PHP_SAPI_PREFIX` - Path to PHP build root
//!
//! If not set, the build script checks these fallback locations:
//! - `~/.ripht/php` (project-recommended location)
//! - `~/.local/php` (common user install location)
//! - `/usr/local` (system location)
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

use std::env;
use std::path::{Path, PathBuf};

mod build_contract;
#[path = "link_plan_gen.rs"]
mod link_plan_gen;

use build_contract::{
    cargo_plan, cargo_plan_from_bytes, docs_rs_enabled, fallback_prefixes,
    invalid_prefix_message, link_plan_input, missing_prefix_message,
    php_include_dir, sapi_shim_defines, select_php_prefix, LinkPlanInput,
    LinkPlanOutput, PrefixSelectionError, StaticPhpLinkOwner,
    CONSUMER_LINKS_STATIC_PHP_FEATURE_ENV, LEGACY_LINK_PLAN, LINK_PLAN,
    PHP_PREFIX_ENV,
};

/// C sources compiled into the SAPI shim archive.
///
/// These live as tracked files rather than as a string literal in this script.
/// A raw string delimited by `r#"` terminates on the byte sequence `"#`, so a C
/// string or `#pragma` containing it would silently close the literal and
/// surface as a Rust syntax error a hundred lines later. Tracked files also give
/// per-file rebuild granularity — touching one shim function no longer reruns
/// the link plan's archive hashing — and let clang tooling see the sources.
/// The most nodes one request's trace can hold.
///
/// Defined here so the C tracer and the Rust surface cannot disagree: C
/// receives it as a `-D`, Rust as a generated constant. A second copy anywhere
/// is a second policy waiting to drift from this one.
const MAX_TRACE_NODES: u32 = 65_536;
const TRACER_TEST_HOOKS_FEATURE_ENV: &str = "CARGO_FEATURE_TRACER_TEST_HOOKS";

const SHIM_SOURCES: [&str; 3] = [
    "csrc/ripht_sapi_shim.c",
    "csrc/ripht_module.c",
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

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=build_contract.rs");
    println!("cargo:rerun-if-env-changed={PHP_PREFIX_ENV}");
    println!(
        "cargo:rerun-if-env-changed={CONSUMER_LINKS_STATIC_PHP_FEATURE_ENV}"
    );
    println!("cargo:rerun-if-env-changed=DOCS_RS");
    println!("cargo:rerun-if-env-changed=CC");
    println!("cargo:rerun-if-env-changed={TRACER_TEST_HOOKS_FEATURE_ENV}");
    println!("cargo:rustc-check-cfg=cfg(bindgen_available)");

    let link_owner = StaticPhpLinkOwner::from_consumer_feature(
        env::var_os(CONSUMER_LINKS_STATIC_PHP_FEATURE_ENV).is_some(),
    );
    println!("cargo::metadata=link_owner={}", link_owner.metadata_value());

    if docs_rs_enabled(
        env::var("DOCS_RS")
            .ok()
            .as_deref(),
    ) {
        println!("cargo:warning=Building docs - skipping PHP linking");
        return;
    }

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let prefix = find_php_prefix(&target_os, &target_arch, &target_env);
    let link_plan = link_plan_input(&prefix, &target_os)
        .unwrap_or_else(|error| panic!("{error}"));

    println!("Using PHP prefix: {}", prefix.display());

    let lib_dir = prefix.join("lib");
    if lib_dir.exists() {
        println!("cargo:rustc-link-search=native={}", lib_dir.display());
    }

    // Both names are watched: a plan appearing under either changes the build,
    // and watching only the one that happens to exist today would miss a prefix
    // regenerated under the other.
    for name in [LINK_PLAN, LEGACY_LINK_PLAN] {
        println!("cargo:rerun-if-changed={}", lib_dir.join(name).display());
    }
    let libphp_path = lib_dir.join("libphp.a");
    if !libphp_path.exists() {
        panic!(
            "ripht-php-sapi requires static linking but libphp.a was not found at: {}\n\
             Set RIPHT_PHP_SAPI_PREFIX to a PHP prefix containing lib/libphp.a (embed SAPI built as static).",
            libphp_path.display()
        );
    }

    println!("Linking against: {}", libphp_path.display());

    emit_link_plan(
        &prefix,
        link_plan,
        link_owner,
        &target_os,
        &target_arch,
        &target_env,
    );

    compile_sapi_shim(&prefix);
    generate_bindgen_validation(&prefix);
}

fn find_php_prefix(
    target_os: &str,
    target_arch: &str,
    target_env: &str,
) -> PathBuf {
    let explicit = env::var_os(PHP_PREFIX_ENV).map(PathBuf::from);
    let fallbacks = env::var("HOME")
        .map(|home| fallback_prefixes(&home).to_vec())
        .unwrap_or_else(|_| vec![PathBuf::from("/usr/local")]);

    match select_php_prefix(
        target_os,
        target_arch,
        target_env,
        explicit.as_deref(),
        &fallbacks,
    ) {
        Ok(prefix) => prefix,
        Err(PrefixSelectionError::ExplicitInvalid { prefix, cause }) => {
            if matches!(
                &cause,
                build_contract::PrefixValidationError::InvalidLinkPlan { .. }
            ) {
                panic!("{cause}");
            }
            panic!(
                "{}\nCause: {cause}",
                invalid_prefix_message(&prefix, target_os)
            );
        }
        Err(PrefixSelectionError::NoUsableFallback) => {
            panic!("{}", missing_prefix_message(target_os));
        }
        Err(PrefixSelectionError::UnsupportedTarget(target)) => {
            panic!(
                "RIPHT_STATIC_PHP_TARGET_UNSUPPORTED: static PHP linking is \
                 supported on macos and linux, not {target}"
            );
        }
    }
}

/// Resolves the link plan and emits it to Cargo.
///
/// macOS derives when no plan is staged and cross-checks a staged plan. Linux
/// only validates its staged plan; the macOS generator is unreachable there.
fn emit_link_plan(
    prefix: &Path,
    input: LinkPlanInput,
    link_owner: StaticPhpLinkOwner,
    target_os: &str,
    target_arch: &str,
    target_env: &str,
) {
    let plan = match input {
        LinkPlanInput::Derived => {
            let bytes = link_plan_gen::generate(
                target_os,
                target_arch,
                target_env,
                prefix,
            )
            .unwrap_or_else(|error| {
                panic!(
                    "RIPHT_LINK_PLAN_REQUIRED: the prefix stages no link plan, and one \
                     could not be derived from it: {error}"
                )
            });
            cargo_plan_from_bytes(
                target_os,
                target_arch,
                target_env,
                prefix,
                &bytes,
                "derived plan",
            )
            .unwrap_or_else(|error| {
                panic!("RIPHT_LINK_PLAN_INVALID: derived plan {error}")
            })
        }
        LinkPlanInput::Staged(staged) => {
            if let Some(warning) = staged.warning() {
                println!("cargo:warning={}", warning.message());
            }

            let plan = cargo_plan(
                target_os,
                target_arch,
                target_env,
                prefix,
                staged.path(),
            )
            .unwrap_or_else(|error| panic!("RIPHT_LINK_PLAN_INVALID: {error}"));

            if target_os == "macos" {
                match link_plan_gen::generate(
                    target_os,
                    target_arch,
                    target_env,
                    prefix,
                ) {
                    Ok(bytes) => compare_derived(
                        target_os,
                        target_arch,
                        target_env,
                        prefix,
                        &bytes,
                        &plan,
                    ),
                    Err(error) => println!(
                        "cargo:warning=RIPHT_LINK_PLAN_CROSS_CHECK_UNAVAILABLE: \
                         link plan staged at {} is in use; deriving one from the \
                         prefix failed: {error}",
                        staged.path().display()
                    ),
                }
            }

            plan
        }
    };

    for archive in &plan.archives {
        println!("cargo:rerun-if-changed={}", prefix.join(archive).display());
    }
    for directive in link_owner.directives(&plan) {
        println!("cargo:{directive}");
    }
}

/// Warns when the derived plan would not have matched the staged one.
///
/// Compared after both have been through the contract, so this reports a real
/// difference in linker inputs rather than a formatting one.
fn compare_derived(
    target_os: &str,
    target_arch: &str,
    target_env: &str,
    prefix: &Path,
    derived: &[u8],
    staged: &LinkPlanOutput,
) {
    match cargo_plan_from_bytes(
        target_os,
        target_arch,
        target_env,
        prefix,
        derived,
        "derived plan",
    ) {
        Ok(mine) if mine.directives == staged.directives => {}
        Ok(mine) => println!(
            "cargo:warning=RIPHT_LINK_PLAN_DIVERGENCE: the derived link plan differs from the staged one \
             ({} directives against {}); the staged plan is in use",
            mine.directives.len(),
            staged.directives.len()
        ),
        Err(error) => println!(
            "cargo:warning=RIPHT_LINK_PLAN_DERIVED_INVALID: the derived link plan does not satisfy the contract: {error}; \
             the staged plan is in use"
        ),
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

    let mut build = cc::Build::new();
    for source in SHIM_SOURCES {
        build.file(source);
    }
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    for define in sapi_shim_defines(&target_os) {
        build.define(define, None);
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

fn generate_bindgen_validation(php_prefix: &Path) {
    use std::fs;

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let output_path = out_dir.join("bindgen_validation.rs");

    let Some(include_dir) = php_include_dir(php_prefix) else {
        println!("cargo:warning=PHP SAPI.h not found, writing stub bindgen_validation.rs");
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
    let wrapper_content = format!(
        r#"
#include "{}"
#include "{}"
"#,
        php_header.display(),
        sapi_header.display()
    );

    let wrapper_path = out_dir.join("bindgen_wrapper.h");
    fs::write(&wrapper_path, wrapper_content)
        .expect("Failed to write bindgen wrapper");

    let bindings = bindgen::Builder::default()
        .header(wrapper_path.to_string_lossy())
        .clang_arg(format!("-I{}", main_include.display()))
        .clang_arg(format!("-I{}", zend_include.display()))
        .clang_arg(format!("-I{}", tsrm_include.display()))
        .clang_arg(format!("-I{}", include_dir.display()))
        .allowlist_type("_sapi_globals_struct")
        .allowlist_type("_sapi_module_struct")
        .allowlist_type("sapi_request_info")
        .allowlist_type("_sapi_headers_struct")
        .allowlist_type("sapi_header_struct")
        .allowlist_type("_zend_llist")
        .allowlist_type("_zend_llist_element")
        .allowlist_type("_sapi_request_parse_body_context")
        .opaque_type("_zval_struct")
        .opaque_type("_zend_array")
        .opaque_type("_zend_object")
        .opaque_type("_zend_string")
        .opaque_type("_zend_class_entry")
        .opaque_type("_zend_fcall_info_cache")
        .opaque_type("_zend_function")
        .opaque_type("_zend_function_entry")
        .opaque_type("_zend_module_entry")
        .opaque_type("_php_stream")
        .opaque_type("_sapi_post_entry")
        .derive_debug(true)
        .derive_default(false)
        .layout_tests(false)
        .generate_comments(false)
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
        .generate();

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
            println!("cargo:warning=Bindgen generation failed: {}", e);
            fs::write(
                &output_path,
                "// Bindgen generation failed - see build warnings\n",
            )
            .expect("Failed to write error stub");
        }
    }
}
