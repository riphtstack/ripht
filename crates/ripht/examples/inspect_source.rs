//! Index and query a Composer project without starting PHP.
//!
//! `cargo run -p ripht --example inspect_source --no-default-features --features app,ast --locked --offline`

use std::error::Error;
use std::num::NonZeroUsize;
use std::path::Path;

use ripht::advanced::ast::{ProjectSourcePolicy, SourceFactPolicy};
use ripht::ast::DeclarationQuery;
use ripht::{App, SourceIntelligence};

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
