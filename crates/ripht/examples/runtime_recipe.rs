//! Create provider-neutral runtime inputs through the stable build facade.
//!
//! This example needs no PHP runtime:
//! `cargo run -p ripht --example runtime_recipe --no-default-features --features build --locked --offline`

use ripht::build::{
    BuildSapi, PackageSourcePolicy, ResolvedArtifact, ResolvedArtifactKind, RuntimeBuildLock,
    RuntimeRecipe,
};
use ripht::runtime::{ExtensionInputs, ProviderPin, RuntimeTargetTriple};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let target = RuntimeTargetTriple::new("aarch64-apple-darwin")?;
    let extensions = ExtensionInputs {
        baseline: vec!["curl".into(), "mbstring".into(), "swoole".into()],
        ..ExtensionInputs::new()
    }
    .resolve()?;
    let recipe = RuntimeRecipe::builder("8.5.10", target.clone(), extensions)
        .sapi(BuildSapi::Cli)
        .sapi(BuildSapi::Embed)
        .package("php")
        .package_source_policy(PackageSourcePolicy::SourceOnly)
        .build()?;
    let provider = ProviderPin::new("example-provider", "1.0.0", target, "1".repeat(64))?;
    let build_lock = RuntimeBuildLock::new(
        &recipe,
        provider,
        vec![ResolvedArtifact::new(
            "php",
            ResolvedArtifactKind::Source,
            "https://example.com/php-8.5.10.tar.xz",
            "2".repeat(64),
        )?],
    )?;

    println!("php={}", recipe.php_version());
    println!("target={}", recipe.target().triple());
    println!("artifacts={}", build_lock.artifacts().len());
    println!("recipe_sha256={}", build_lock.recipe_sha256());

    Ok(())
}
