//! `App::trace` in one process: the engine boots with the tracer, the app's
//! selection applies to its own requests, and a selection set through
//! `Engine` is in place again after each one.

use std::error::Error;
use std::fs;
use std::path::Path;

use ripht::execution::{ExecutionResult, TraceError, TracePatterns};
use ripht::{App, Engine};

fn main() -> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    write_app(project.path())?;
    let app = App::discover(project.path())?;
    #[cfg(feature = "native-functions")]
    let app = app.function(ripht::NativeFunction::new(
        "slugify",
        ["text"],
        |text: &str| {
            text.split_whitespace()
                .collect::<Vec<_>>()
                .join("-")
                .to_lowercase()
        },
    )?)?;
    let traced = app.clone().trace(
        TracePatterns::new()
            .include("slugify")
            .include("greet")
            .include("json_*"),
    );

    #[cfg(feature = "native-functions")]
    assert_eq!(
        calls(traced.get("/?title=Hello+Rust").send()?),
        "slugify\ngreet\n  json_encode"
    );
    #[cfg(not(feature = "native-functions"))]
    assert_eq!(
        calls(traced.get("/?name=Rust").send()?),
        "greet\n  json_encode"
    );

    Engine::set_trace_patterns(&TracePatterns::new().include("json_encode"))?;
    assert_eq!(calls(app.get("/?name=Rust").send()?), "json_encode");
    assert_eq!(
        calls(traced.get("/?name=Rust").send()?),
        "greet\n  json_encode"
    );
    assert_eq!(calls(app.get("/?name=Rust").send()?), "json_encode");

    let malformed = app
        .clone()
        .trace(TracePatterns::new().include("A".repeat(400)))
        .get("/?name=Rust")
        .send();
    assert!(
        matches!(
            malformed,
            Err(ripht::Error::Trace(TraceError::InvalidPattern(_)))
        ),
        "{malformed:?}"
    );
    assert_eq!(calls(app.get("/?name=Rust").send()?), "json_encode");

    #[cfg(feature = "native-functions")]
    {
        let without_functions = App::discover(project.path())?
            .trace(TracePatterns::new().include("greet"))
            .get("/?name=Rust")
            .send();
        assert!(
            matches!(
                without_functions,
                Err(ripht::Error::Native(
                    ripht::NativeFunctionError::DifferentRegistration
                ))
            ),
            "{without_functions:?}"
        );
    }

    Ok(())
}

fn write_app(root: &Path) -> std::io::Result<()> {
    fs::write(root.join("composer.json"), "{}")?;
    fs::create_dir(root.join("public"))?;
    fs::write(
        root.join("public/index.php"),
        r#"<?php

declare(strict_types=1);

function greet(string $name): string
{
    return json_encode(['hello' => $name], JSON_THROW_ON_ERROR);
}

$name = $_GET['name'] ?? 'world';
if (isset($_GET['title']) && function_exists('slugify')) {
    $name = slugify($_GET['title']);
}

echo greet($name);
"#,
    )
}

fn calls(result: ExecutionResult) -> String {
    assert_eq!(result.status(), 200, "{}", result.text());
    result
        .trace()
        .into_iter()
        .flat_map(|trace| trace.nodes())
        .map(|node| format!("{}{}", "  ".repeat(node.depth as usize), node.name))
        .collect::<Vec<_>>()
        .join("\n")
}
