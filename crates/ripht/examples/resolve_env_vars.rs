//! Resolve immutable environment-variable layers without changing the parent process.
//!
//! `cargo run -p ripht --example resolve_env_vars --no-default-features --features env --locked --offline`

use std::error::Error;

use ripht::EnvVars;

fn main() -> Result<(), Box<dyn Error>> {
    let builder = EnvVars::builder()
        .values("project defaults", [("APP_ENV", "local"), ("WORKERS", "2")])
        .values("deployment", [("APP_ENV", "production")]);
    let env_vars = builder.build()?;
    let mode = env_vars.get("APP_ENV").expect("example defines APP_ENV");

    println!("mode={}", mode.value().as_os_str().to_string_lossy());
    println!("source={}", mode.source().name());
    println!("history={}", env_vars.history("APP_ENV").len());

    Ok(())
}
