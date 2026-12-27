//! Run an app in-process with nested PHP function tracing, an exclude pattern,
//! wall-clock span offsets, and observed argument/return type capture.
//!
//! Run from the workspace root with `RIPHT_PHP_SAPI_PREFIX` set:
//! `cargo run -p ripht --features app,run --example trace_in_process`

use std::error::Error;
use std::path::Path;

use ripht::App;
use ripht::execution::{TracePatterns, ValueKind};

fn main() -> Result<(), Box<dyn Error>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/php/trace");
    let patterns = TracePatterns::new()
        .include("Acme\\TraceDemo\\*")
        .include("PDO::*")
        .include("PDOStatement::*")
        .include("json_encode")
        .exclude("Acme\\TraceDemo\\Internal\\*")
        .capture_types(true);

    let response = App::discover(root)?
        .trace(patterns)
        .get("/?sku=pump-400&qty=3")
        .send()?;

    println!("status: {}", response.status());
    print!("body: {}", response.text());
    assert_eq!(response.status(), 200, "{}", response.text());
    assert!(
        response.text().contains("\"totalCents\":37500"),
        "{}",
        response.text()
    );

    let trace = response.trace().ok_or("expected an in-process trace")?;
    assert!(
        trace.started_unix_ns() > 0,
        "expected wall-clock start time"
    );
    println!(
        "\ncall tree (started_unix_ns={}, {} selected calls):",
        trace.started_unix_ns(),
        trace.calls()
    );
    for (index, node) in trace.nodes().iter().enumerate() {
        let offset_us = trace.started_ns(index).unwrap_or(0) / 1_000;
        println!(
            "{}{} (+{} µs, {} µs)",
            "  ".repeat(node.depth as usize),
            node.name,
            offset_us,
            node.elapsed_ns / 1_000,
        );
    }

    println!("\nobserved argument and return types:");
    for function in trace.types() {
        let args = function
            .arguments
            .iter()
            .map(format_type_set)
            .collect::<Vec<_>>()
            .join(", ");
        println!(
            "  {}({args}) -> {}",
            function.name,
            format_type_set(&function.returns)
        );
    }

    let names = trace
        .nodes()
        .iter()
        .map(|node| node.name.as_ref())
        .collect::<Vec<_>>();
    assert!(trace.nodes().iter().any(|node| node.depth >= 1));
    for expected in [
        "Acme\\TraceDemo\\Checkout::submit",
        "Acme\\TraceDemo\\Pricing::quote",
        "PDO::prepare",
        "PDOStatement::execute",
        "json_encode",
    ] {
        assert!(names.contains(&expected), "missing {expected} in {names:?}");
    }
    assert!(
        !names.iter().any(|name| name.contains("Internal\\Format")),
        "excluded helper leaked into {names:?}"
    );

    let submit_types = trace
        .types()
        .iter()
        .find(|entry| entry.name.as_ref() == "Acme\\TraceDemo\\Checkout::submit")
        .ok_or("missing Checkout::submit types")?;
    assert!(
        submit_types
            .arguments
            .first()
            .is_some_and(|arg| arg.kinds().contains(&ValueKind::Object)
                && arg
                    .classes()
                    .iter()
                    .any(|class| class.as_ref() == "Acme\\TraceDemo\\LineItem")),
        "expected LineItem in Checkout::submit arg 0: {submit_types:?}"
    );

    Ok(())
}

fn format_type_set(set: &ripht::execution::TypeSet) -> String {
    if set.is_empty() {
        return "never".to_owned();
    }
    let mut parts = set
        .kinds()
        .iter()
        .map(|kind| format!("{kind:?}"))
        .collect::<Vec<_>>();
    for class in set.classes() {
        parts.push(class.to_string());
    }
    parts.join("|")
}
