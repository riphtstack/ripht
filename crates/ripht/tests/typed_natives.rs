#![cfg(all(feature = "native-functions", feature = "app"))]

use std::fs;

use ripht::{App, NativeFunction, PhpException, PhpValue};

#[test]
fn typed_functions_reflect_and_execute_their_rust_signatures()
-> Result<(), Box<dyn std::error::Error>> {
    let project = tempfile::tempdir()?;
    fs::write(project.path().join("composer.json"), "{}")?;
    fs::create_dir(project.path().join("public"))?;
    fs::write(
        project.path().join("public/index.php"),
        r#"<?php
        $f = new ReflectionFunction('greeter_format');
        $p = $f->getParameters();
        $wrong = [];
        foreach ([
            fn() => greeter_format(),
            fn() => greeter_format("bad", null, null, null, 0),
            fn() => greeter_format("\xff", null, null),
            fn() => greeter_format('panic', null, null),
        ] as $call) {
            try { $call(); } catch (Throwable $e) { $wrong[] = $e::class; }
        }
        echo json_encode([
            'return' => (string)$f->getReturnType(),
            'names' => array_map(fn($arg) => $arg->getName(), $p),
            'types' => array_map(fn($arg) => (string)$arg->getType(), $p),
            'required' => $f->getNumberOfRequiredParameters(),
            'default' => $p[3]->isDefaultValueAvailable() && $p[3]->getDefaultValue() === null,
            'call' => greeter_format(weight: 4, count: 2, label: 'Ripht', loud: true),
            'null' => greeter_format('Ripht', null, null),
            'plain' => greeter_count(),
            'void' => (string)(new ReflectionFunction('greeter_finish'))->getReturnType(),
            'map' => greeter_mixed(['name' => 'Ripht']),
            'throws' => $wrong,
        ]);"#,
    )?;
    let format = NativeFunction::new(
        "greeter_format",
        ["label", "count", "loud", "weight"],
        |label: &str,
         count: Option<i64>,
         loud: Option<bool>,
         weight: Option<f64>|
         -> Result<String, PhpException> {
            assert_ne!(label, "panic", "test panic");
            let label = if loud.unwrap_or_default() {
                label.to_uppercase()
            } else {
                label.to_owned()
            };
            Ok(format!(
                "{label}:{}:{}",
                count.unwrap_or_default(),
                weight.unwrap_or_default()
            ))
        },
    )?
    .default_null(["weight"])?;
    let app = App::discover(project.path())?
        .function(format.clone())?
        .function(NativeFunction::new("greeter_count", [], || 4_i64)?)?
        .function(NativeFunction::new("greeter_finish", [], || ())?)?
        .function(NativeFunction::new(
            "greeter_mixed",
            ["value"],
            |value: PhpValue| value,
        )?)?;

    assert!(
        App::discover(project.path())?
            .function(format)?
            .function(NativeFunction::new("GREETER_FORMAT", [], || ())?)
            .is_err()
    );

    let body = app.get("/").send()?.into_body();
    let facts: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(
        facts,
        serde_json::json!({
            "return": "string",
            "names": ["label", "count", "loud", "weight"],
            "types": ["string", "?int", "?bool", "?float"],
            "required": 3,
            "default": true,
            "call": "RIPHT:2:4",
            "null": "Ripht:0:0",
            "plain": 4,
            "void": "void",
            "map": {"name": "Ripht"},
            "throws": ["ArgumentCountError", "ArgumentCountError", "ValueError", "Error"],
        })
    );
    assert_eq!(app.clone().get("/").send()?.body(), body);
    assert!(App::discover(project.path())?.get("/").send().is_err());
    Ok(())
}
