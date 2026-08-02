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
//! The prefix must contain Consumer's schema-4 `lib/consumer-link-plan.json`. Both Consumer and
//! ripht consume that exact final-prefix plan; neither guesses linker inputs.
//!
//! Configure which PHP build to use via environment variables:
//! - `RIPHT_PHP_SAPI_PREFIX` - Path to PHP build root
//!
//! If not set, the build script checks these fallback locations:
//! - `~/.ripht/php` (project-recommended location)
//! - `~/.local/php` (common user install location)
//! - `/usr/local` (system location)
//!
//! # Building PHP
//! ```sh
//! ./configure --enable-embed=static --disable-zts [other options...]
//! make && make install INSTALL_ROOT=/path/to/prefix
//! ```
//!
//! # Documentation Builds
//!
//! When `DOCS_RS` is set (docs.rs builds), this script skips all PHP discovery/linking.

use std::env;
use std::path::{Path, PathBuf};

mod build_contract;

use build_contract::{
    cargo_plan, docs_rs_enabled, fallback_prefixes, invalid_prefix_message,
    missing_prefix_message, validate_php_prefix, LINK_PLAN, PHP_PREFIX_ENV,
};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=build_contract.rs");
    println!("cargo:rerun-if-env-changed={PHP_PREFIX_ENV}");
    println!("cargo:rerun-if-env-changed=DOCS_RS");
    println!("cargo:rerun-if-env-changed=CC");
    println!("cargo:rustc-check-cfg=cfg(bindgen_available)");

    if docs_rs_enabled(
        env::var("DOCS_RS")
            .ok()
            .as_deref(),
    ) {
        println!("cargo:warning=Building docs - skipping PHP linking");
        return;
    }

    let prefix = find_php_prefix();

    println!("Using PHP prefix: {}", prefix.display());

    let lib_dir = prefix.join("lib");
    if lib_dir.exists() {
        println!("cargo:rustc-link-search=native={}", lib_dir.display());
    }

    let link_plan = lib_dir.join(LINK_PLAN);
    println!("cargo:rerun-if-changed={}", link_plan.display());

    let libphp_path = lib_dir.join("libphp.a");
    if !libphp_path.exists() {
        panic!(
            "ripht-php-sapi requires static linking but libphp.a was not found at: {}\n\
             Set RIPHT_PHP_SAPI_PREFIX to a PHP prefix containing lib/libphp.a (embed SAPI built as static).",
            libphp_path.display()
        );
    }

    println!("Linking against: {}", libphp_path.display());

    if !link_plan.is_file() {
        panic!(
            "RIPHT_LINK_PLAN_REQUIRED: schema-4 Consumer link plan not found at {}; regenerate the static PHP runtime with Consumer.",
            link_plan.display()
        );
    }
    emit_link_plan(&prefix, &link_plan);

    compile_sapi_shim(&prefix);
    generate_bindgen_validation(&prefix);
}

fn find_php_prefix() -> PathBuf {
    if let Ok(prefix) = env::var(PHP_PREFIX_ENV) {
        let path = PathBuf::from(&prefix);
        if validate_php_prefix(&path) {
            return path;
        }

        panic!("{}", invalid_prefix_message(&path));
    }

    let home = env::var("HOME").unwrap_or_else(|_| String::from("/root"));
    for path in fallback_prefixes(&home) {
        if validate_php_prefix(&path) {
            return path;
        }
    }

    panic!("{}", missing_prefix_message());
}

fn emit_link_plan(prefix: &Path, path: &Path) {
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let plan = cargo_plan(&target_os, &target_arch, prefix, path)
        .unwrap_or_else(|error| panic!("RIPHT_LINK_PLAN_INVALID: {error}"));
    for archive in plan.archives {
        println!("cargo:rerun-if-changed={}", prefix.join(archive).display());
    }
    for directive in plan.directives {
        println!("cargo:{directive}");
    }
}

fn compile_sapi_shim(php_prefix: &Path) {
    use std::fs;

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let Some(include_dir) = php_include_dir(php_prefix) else {
        panic!(
            "RIPHT_SAPI_SHIM_REQUIRED: PHP headers not found under {} (include/php/ or php/ with main/SAPI.h).\n\
             The SAPI shim is mandatory for linking; a prefix without headers cannot build this crate.\n\
             Docs-only builds set DOCS_RS=1, which skips PHP discovery entirely.",
            php_prefix.display()
        );
    };

    let shim_path = out_dir.join("ripht_sapi_shim.c");
    fs::write(
        &shim_path,
        r#"#include <stdarg.h>
#include <stdint.h>
#include <main/php.h>
#include <main/php_streams.h>
#include <main/php_variables.h>
#include <Zend/zend_call_stack.h>

int ripht_php_sapi_exit_status(void) {
    return EG(exit_status);
}

void ripht_php_sapi_reset_exit_status(void) {
    EG(exit_status) = 0;
}

void ripht_sapi_error_shim(int type, const char *error_msg, ...) {
    (void) type;
    (void) error_msg;
}

void ripht_sapi_set_skip_shebang(uint8_t skip) {
    CG(skip_shebang) = skip != 0;
}

void ripht_sapi_disable_script_chdir(void) {
    SG(options) |= SAPI_OPTION_NO_CHDIR;
}

/* Recomputes the engine's stack bounds for the calling thread. The bounds
 * are captured once per zend_call_stack_init call, not per request; a host
 * whose engine thread changed between requests would otherwise run scripts
 * against a dead thread's stack range and trip (or miss) the stack-limit
 * detector arbitrarily. No-op when the engine was built without
 * ZEND_CHECK_STACK_LIMIT. */
void ripht_sapi_refresh_stack_limits(void) {
#ifdef ZEND_CHECK_STACK_LIMIT
    zend_call_stack_init();
#endif
}

void ripht_sapi_register_cli_file_handles(void) {
    php_stream *stream_in;
    php_stream *stream_out;
    php_stream *stream_err;
    zend_constant constant_in;
    zend_constant constant_out;
    zend_constant constant_err;

    stream_in = php_stream_open_wrapper_ex("php://stdin", "rb", 0, NULL, NULL);
    stream_out = php_stream_open_wrapper_ex("php://stdout", "wb", 0, NULL, NULL);
    stream_err = php_stream_open_wrapper_ex("php://stderr", "wb", 0, NULL, NULL);

    if (stream_in) {
        stream_in->flags |= PHP_STREAM_FLAG_NO_RSCR_DTOR_CLOSE;
    }
    if (stream_out) {
        stream_out->flags |= PHP_STREAM_FLAG_NO_RSCR_DTOR_CLOSE;
    }
    if (stream_err) {
        stream_err->flags |= PHP_STREAM_FLAG_NO_RSCR_DTOR_CLOSE;
    }

    if (stream_in == NULL || stream_out == NULL || stream_err == NULL) {
        if (stream_in) {
            php_stream_close(stream_in);
        }
        if (stream_out) {
            php_stream_close(stream_out);
        }
        if (stream_err) {
            php_stream_close(stream_err);
        }
        return;
    }

    php_stream_to_zval(stream_in, &constant_in.value);
    php_stream_to_zval(stream_out, &constant_out.value);
    php_stream_to_zval(stream_err, &constant_err.value);

    Z_CONSTANT_FLAGS(constant_in.value) = 0;
    constant_in.name = zend_string_init_interned("STDIN", sizeof("STDIN") - 1, 0);
    zend_register_constant(&constant_in);

    Z_CONSTANT_FLAGS(constant_out.value) = 0;
    constant_out.name = zend_string_init_interned("STDOUT", sizeof("STDOUT") - 1, 0);
    zend_register_constant(&constant_out);

    Z_CONSTANT_FLAGS(constant_err.value) = 0;
    constant_err.name = zend_string_init_interned("STDERR", sizeof("STDERR") - 1, 0);
    zend_register_constant(&constant_err);
}

void ripht_sapi_register_cli_args(
    zval *track_vars_array,
    uint32_t argc,
    const char * const *argv,
    const size_t *argv_lens
) {
    zval global_argv;
    zval global_argc;

    if (track_vars_array != NULL) {
        zval server_argv;
        zval server_argc;

        array_init_size(&server_argv, argc);
        for (uint32_t i = 0; i < argc; i++) {
            add_next_index_stringl(&server_argv, argv[i], argv_lens[i]);
        }
        php_register_variable_ex("argv", &server_argv, track_vars_array);

        ZVAL_LONG(&server_argc, argc);
        php_register_variable_ex("argc", &server_argc, track_vars_array);
    }

    array_init_size(&global_argv, argc);
    for (uint32_t i = 0; i < argc; i++) {
        add_next_index_stringl(&global_argv, argv[i], argv_lens[i]);
    }
    zend_hash_str_update(&EG(symbol_table), "argv", sizeof("argv") - 1, &global_argv);

    ZVAL_LONG(&global_argc, argc);
    zend_hash_str_update(&EG(symbol_table), "argc", sizeof("argc") - 1, &global_argc);
}

typedef int (*ripht_array_visit_func)(
    uint8_t key_kind,
    const char *key,
    size_t key_len,
    uint64_t index,
    const zval *value,
    void *ctx
);

uint32_t ripht_zval_type(const zval *value) {
    if (value == NULL) {
        return IS_UNDEF;
    }

    ZVAL_DEREF(value);

    return Z_TYPE_P(value);
}

int64_t ripht_zval_long(const zval *value) {
    ZVAL_DEREF(value);

    return Z_LVAL_P(value);
}

double ripht_zval_double(const zval *value) {
    ZVAL_DEREF(value);

    return Z_DVAL_P(value);
}

const char *ripht_zval_string_ptr(const zval *value) {
    ZVAL_DEREF(value);

    return Z_STRVAL_P(value);
}

size_t ripht_zval_string_len(const zval *value) {
    ZVAL_DEREF(value);

    return Z_STRLEN_P(value);
}

uint32_t ripht_array_len(const zval *value) {
    ZVAL_DEREF(value);

    if (Z_TYPE_P(value) != IS_ARRAY) {
        return 0;
    }

    return zend_hash_num_elements(Z_ARRVAL_P(value));
}

int ripht_array_is_list(const zval *value) {
    ZVAL_DEREF(value);

    if (Z_TYPE_P(value) != IS_ARRAY) {
        return 0;
    }

    return zend_array_is_list(Z_ARRVAL_P(value)) ? 1 : 0;
}

int ripht_array_visit(const zval *value, ripht_array_visit_func visit, void *ctx) {
    zend_string *key;
    zend_ulong index;
    zval *item;

    if (value == NULL || visit == NULL) {
        return 0;
    }

    ZVAL_DEREF(value);

    if (Z_TYPE_P(value) != IS_ARRAY) {
        return 0;
    }

    ZEND_HASH_FOREACH_KEY_VAL(Z_ARRVAL_P(value), index, key, item) {
        ZVAL_DEREF(item);

        if (key != NULL) {
            if (!visit(1, ZSTR_VAL(key), ZSTR_LEN(key), 0, item, ctx)) {
                return 0;
            }
        } else if (!visit(0, NULL, 0, index, item, ctx)) {
            return 0;
        }
    } ZEND_HASH_FOREACH_END();

    return 1;
}

int ripht_array_init(zval *value, uint32_t capacity) {
    if (value == NULL) {
        return 0;
    }

    array_init_size(value, capacity);

    return 1;
}

void ripht_zval_set_null(zval *value) {
    if (value != NULL) {
        ZVAL_NULL(value);
    }
}

void ripht_zval_set_bool(zval *value, uint8_t enabled) {
    if (value != NULL) {
        ZVAL_BOOL(value, enabled != 0);
    }
}

void ripht_zval_set_long(zval *value, int64_t number) {
    if (value != NULL) {
        ZVAL_LONG(value, number);
    }
}

void ripht_zval_set_double(zval *value, double number) {
    if (value != NULL) {
        ZVAL_DOUBLE(value, number);
    }
}

void ripht_zval_set_stringl(zval *value, const char *bytes, size_t len) {
    if (value != NULL) {
        ZVAL_STRINGL(value, bytes, len);
    }
}

int ripht_array_add_next_zval(zval *array, zval *value) {
    if (array == NULL || value == NULL || Z_TYPE_P(array) != IS_ARRAY) {
        return 0;
    }

    return zend_hash_next_index_insert(Z_ARRVAL_P(array), value) != NULL;
}

int ripht_array_add_index_zval(zval *array, uint64_t index, zval *value) {
    if (array == NULL || value == NULL || Z_TYPE_P(array) != IS_ARRAY) {
        return 0;
    }

    return zend_hash_index_update(Z_ARRVAL_P(array), index, value) != NULL;
}

int ripht_array_add_assoc_zval(zval *array, const char *key, size_t key_len, zval *value) {
    if (array == NULL || key == NULL || value == NULL || Z_TYPE_P(array) != IS_ARRAY) {
        return 0;
    }

    return zend_hash_str_update(Z_ARRVAL_P(array), key, key_len, value) != NULL;
}
"#,
    )
    .expect("Failed to write SAPI shim");

    cc::Build::new()
        .file(&shim_path)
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

fn php_include_dir(php_prefix: &Path) -> Option<PathBuf> {
    let include_candidates = [
        php_prefix
            .join("include")
            .join("php"),
        php_prefix.join("php"),
    ];

    include_candidates
        .into_iter()
        .find(|p| {
            p.join("main")
                .join("SAPI.h")
                .exists()
        })
}
