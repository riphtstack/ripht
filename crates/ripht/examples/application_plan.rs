//! Capture project-backed application facts without starting PHP.
//!
//! `cargo run -p ripht --example application_plan --no-default-features --features app --locked --offline`

use std::error::Error;
use std::path::Path;

use ripht::App;
use ripht::advanced::environment::EnvironmentBuilder;
use ripht::app::RuntimeIdentity;
use ripht::environment::EnvironmentSource;

fn main() -> Result<(), Box<dyn Error>> {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/project");
    let app = App::discover(&fixture)?;

    let mut environment = EnvironmentBuilder::new();
    environment.add_values(EnvironmentSource::named("example"), [("APP_ENV", "demo")])?;

    // The empty byte string is an example fixture, not a PHP runtime artifact.
    // A host supplies a fingerprint derived from its selected runtime inputs.
    let runtime = RuntimeIdentity::new(
        "8.5",
        "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
    )?;
    let plan = app.into_plan(environment.build(), runtime);

    println!("project={}", plan.root().display());
    println!("php={}", plan.runtime().php_version());
    println!(
        "console={}",
        plan.require_console()?.script().declared().display()
    );
    println!(
        "web={}",
        plan.require_web()?.front_controller().declared().display()
    );

    Ok(())
}
