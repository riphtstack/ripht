//! Resolve immutable environment layers without changing the parent process.
//!
//! `cargo run -p ripht --example resolve_environment --no-default-features --features env --locked --offline`

use std::error::Error;
use std::ffi::OsStr;

use ripht::advanced::environment::EnvironmentBuilder;
use ripht::environment::EnvironmentSource;

fn main() -> Result<(), Box<dyn Error>> {
    let mut builder = EnvironmentBuilder::new();
    builder.add_values(
        EnvironmentSource::named("project defaults"),
        [("APP_MODE", "development"), ("WORKERS", "2")],
    )?;
    builder.add_values(
        EnvironmentSource::named("deployment"),
        [("APP_MODE", "production")],
    )?;
    let environment = builder.build();
    let mode = environment
        .get(OsStr::new("APP_MODE"))
        .expect("example defines APP_MODE");

    println!("mode={}", mode.value().as_os_str().to_string_lossy());
    println!("source={}", mode.source().name());
    println!(
        "history={}",
        environment.history(OsStr::new("APP_MODE")).len()
    );

    Ok(())
}
