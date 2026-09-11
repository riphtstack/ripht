//! Resolve one PHP extension profile through the stable runtime facade.
//!
//! This example needs no PHP runtime:
//! `cargo run -p ripht --example runtime_profile --no-default-features --features runtime --locked --offline`

use ripht::runtime::ExtensionInputs;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let extensions = ExtensionInputs {
        baseline: vec!["curl".into(), "PDO_MYSQL".into()],
        composer_required: vec!["ext-mbstring".into(), "ext-pdo_mysql".into()],
        explicit_additions: vec!["redis".into(), "curl".into()],
    }
    .resolve()?;

    for extension in &extensions {
        let sources = extension
            .sources()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        println!("{} ({sources})", extension.name());
    }

    Ok(())
}
