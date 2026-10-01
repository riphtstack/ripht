//! Index and query a Composer project without starting PHP.
//!
//! `cargo run -p ripht --example inspect_source --no-default-features --features app,ast --locked --offline`

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::{error::Error, num::NonZeroUsize, path::Path};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use ripht::{
    App, SourceIntelligence,
    advanced::ast::{ProjectSourcePolicy, SourceFactPolicy},
    ast::DeclarationQuery,
};

/// Project indexing runs on Linux and macOS.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn main() {
    eprintln!("inspect_source: project indexing runs on Linux and macOS");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn main() -> Result<(), Box<dyn Error>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/project");
    let app = App::discover(&root)?;
    let descriptor = app.descriptor();
    let source = SourceIntelligence::builder()
        .worker_count(NonZeroUsize::MIN)
        .project_policy(ProjectSourcePolicy::common())
        .fact_policy(SourceFactPolicy::default().executable_method("execute"))
        .build()?;
    let index = source.index(
        descriptor.root().path(),
        false,
        Some(descriptor.fingerprint().as_str()),
    )?;
    let classes = index.query_declarations(&DeclarationQuery {
        kind: Some("class".to_string()),
        ..DeclarationQuery::default()
    });

    println!("generation={}", index.generation());
    println!("classes={}", classes.declarations.len());
    println!("source_facts={}", index.source_facts().len());

    Ok(())
}
