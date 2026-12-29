//! Register two typed PHP functions in one namespace, call them from a
//! request, and trace them beside the `PDO` methods of an in-memory SQLite
//! query. Exits non-zero when a claim fails.
//!
//! Run from the workspace root with `RIPHT_PHP_SAPI_PREFIX` set:
//! `cargo run -p ripht --features native --example php_functions`

use std::error::Error;
use std::path::Path;

use ripht::execution::TracePatterns;
use ripht::{App, PhpNamespace};

fn main() -> Result<(), Box<dyn Error>> {
    let php = PhpNamespace::new("Pine\\Pumps\\Native")?;
    let slugify = php.function("slugify", ["text"], |text: &str| {
        text.split_whitespace()
            .collect::<Vec<_>>()
            .join("-")
            .to_lowercase()
    })?;
    let part_number = php
        .function(
            "part_number",
            ["slug", "revision"],
            |slug: &str, revision: Option<i64>| match revision {
                Some(revision) => format!("{slug}-r{revision}"),
                None => slug.to_owned(),
            },
        )?
        .default_null(["revision"])?;
    println!("{}", part_number.php_declaration());

    let app = App::discover(Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/php/functions"))?
        .functions([slugify, part_number])?
        .trace(
            TracePatterns::new()
                .include("Pine\\Pumps\\Native\\*")
                .include("PDO::*"),
        );

    let result = app.get("/").send()?;
    print!("{}", result.text());
    assert_eq!(result.status(), 200, "{}", result.text());
    // The second line calls `part_number` without its defaulted revision, and
    // `function_exists` finds `slugify` under an upper-case name.
    assert_eq!(result.text(), "deep-well-400-r3\nsump-pro\nfound\n");

    let nodes = result
        .trace()
        .into_iter()
        .flat_map(|trace| trace.nodes())
        .collect::<Vec<_>>();
    for node in &nodes {
        println!(
            "{}{} {}us",
            "  ".repeat(node.depth as usize),
            node.name,
            node.elapsed_ns / 1_000
        );
    }
    let names = nodes.iter().map(|node| &*node.name).collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "PDO::__construct",
            "PDO::exec",
            "PDO::exec",
            "PDO::query",
            "Pine\\Pumps\\Native\\slugify",
            "Pine\\Pumps\\Native\\part_number",
            "Pine\\Pumps\\Native\\slugify",
            "Pine\\Pumps\\Native\\part_number",
        ]
    );
    assert!(nodes.iter().all(|node| node.depth == 0));

    Ok(())
}
