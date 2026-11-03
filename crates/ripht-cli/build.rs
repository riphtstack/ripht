//! Exports `php_cli_get_shell_callbacks` from the `ripht` binary. PHP's readline
//! extension looks it up by name at startup (`dlsym(RTLD_DEFAULT, ...)`) to
//! install php's interactive shell, `php -a`; an executable exports nothing the
//! linker may drop unless told to keep it.

fn main() {
    match std::env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("macos") => {
            println!("cargo:rustc-link-arg-bins=-Wl,-u,_php_cli_get_shell_callbacks");
        }
        Ok("linux") => {
            println!("cargo:rustc-link-arg-bins=-Wl,-u,php_cli_get_shell_callbacks");
            println!(
                "cargo:rustc-link-arg-bins=-Wl,--export-dynamic-symbol=php_cli_get_shell_callbacks"
            );
        }
        _ => {}
    }
}
