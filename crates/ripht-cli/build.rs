//! Exports the linked PHP's global symbols from the `ripht` binary: a shared
//! extension loaded by `dl()` or `zend_extension` resolves the engine API
//! against the executable, and PHP's readline extension looks up
//! `php_cli_get_shell_callbacks` by name (`dlsym(RTLD_DEFAULT, ...)`) to
//! install php's interactive shell, `php -a`. Without the flag, ld64's
//! dead-code stripping drops every engine function the binary never calls,
//! and a GNU-style linker leaves them out of the dynamic symbol table.

fn main() {
    match std::env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("macos") => {
            println!("cargo:rustc-link-arg-bins=-Wl,-u,_php_cli_get_shell_callbacks");
            println!("cargo:rustc-link-arg-bins=-Wl,-export_dynamic");
        }
        Ok("linux") => {
            println!("cargo:rustc-link-arg-bins=-Wl,-u,php_cli_get_shell_callbacks");
            println!("cargo:rustc-link-arg-bins=-Wl,--export-dynamic");
        }
        _ => {}
    }
}
