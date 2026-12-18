//! Create provider-neutral runtime inputs through the stable build facade.
//!
//! This example needs no PHP runtime:
//! `cargo run -p ripht --example runtime_recipe --no-default-features --features build --locked --offline`

use ripht::build::{
    BuildSapi, PackageSourcePolicy, ResolvedArtifact, ResolvedArtifactKind, RuntimeBuildLock,
    RuntimeRecipe,
};
use ripht::runtime::{
    BuiltExtension, BuiltExtensions, ExtensionArtifact, ExtensionInputs, ExtensionSource,
    PhpExtensionName, ProviderPin, RuntimeTargetTriple,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let target = RuntimeTargetTriple::new("aarch64-apple-darwin")?;
    let extensions = ExtensionInputs {
        baseline: vec!["curl".into(), "igbinary".into(), "mbstring".into()],
        ..ExtensionInputs::new()
    }
    .resolve()?;
    let recipe = RuntimeRecipe::builder("8.5.14", target.clone(), extensions)
        .sapi(BuildSapi::Cli)
        .sapi(BuildSapi::Embed)
        .package("php")
        .package_source_policy(PackageSourcePolicy::SourceOnly)
        .build()?;
    let provider = ProviderPin::new("example-provider", "1.0.0", target, "1".repeat(64))?;
    let igbinary_location = "https://example.com/igbinary-3.2.16.tgz";
    let igbinary_sha256 = "3".repeat(64);
    // A provider reports what it compiled: `curl` and `mbstring` come with PHP,
    // `igbinary` comes from its own artifact, which the lock must also hold.
    let closure = BuiltExtensions::new([
        BuiltExtension::builtin(
            PhpExtensionName::new("curl")?,
            [ExtensionSource::Baseline],
            Some("8.5.14".into()),
        )?,
        BuiltExtension::third_party(
            PhpExtensionName::new("igbinary")?,
            [ExtensionSource::Baseline],
            Some("3.2.16".into()),
            ExtensionArtifact::new(&igbinary_sha256, igbinary_location)?,
        )?,
        BuiltExtension::builtin(
            PhpExtensionName::new("mbstring")?,
            [ExtensionSource::Baseline],
            Some("8.5.14".into()),
        )?,
    ])?;
    let build_lock = RuntimeBuildLock::new_with_resolved_extensions(
        &recipe,
        provider,
        closure,
        vec![
            ResolvedArtifact::new(
                "php",
                ResolvedArtifactKind::Source,
                "https://example.com/php-8.5.14.tar.xz",
                "2".repeat(64),
            )?,
            ResolvedArtifact::new(
                "igbinary",
                ResolvedArtifactKind::Source,
                igbinary_location,
                igbinary_sha256,
            )?,
        ],
    )?;

    println!("php={}", recipe.php_version());
    println!("target={}", recipe.target().triple());
    println!("artifacts={}", build_lock.artifacts().len());
    for extension in build_lock.resolved_extensions() {
        println!("{} {}", extension.name(), extension.origin());
    }
    println!("recipe_sha256={}", build_lock.recipe_sha256());

    Ok(())
}
