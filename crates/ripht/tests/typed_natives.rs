#![cfg(all(feature = "native", feature = "app"))]

use std::fs;

use ripht::{App, PhpException, PhpFunction, PhpValue};

#[test]
fn typed_functions_reflect_and_execute_their_rust_signatures()
-> Result<(), Box<dyn std::error::Error>> {
    let project = tempfile::tempdir()?;
    fs::write(project.path().join("composer.json"), "{}")?;
    fs::create_dir(project.path().join("public"))?;
    fs::write(
        project.path().join("strict.php"),
        r#"<?php declare(strict_types=1);
        $strictErrors = [];
        foreach ([
            fn() => greeter_format(5, null, null),
            fn() => greeter_format('River', '5', null),
            fn() => greeter_format('River', null, 1),
        ] as $call) {
            try { $call(); } catch (TypeError $e) { $strictErrors[] = $e->getMessage(); }
        }
        return $strictErrors;"#,
    )?;
    fs::write(
        project.path().join("public/index.php"),
        r#"<?php
        $f = new ReflectionFunction('greeter_format');
        $p = $f->getParameters();
        $mixed = new ReflectionFunction('greeter_mixed');
        $count = '5';
        $alias = &$count;
        $label = new class {
            public function __toString(): string { return 'River'; }
        };
        $failure = new class {
            public function __toString(): string { throw new LogicException('conversion failed'); }
        };
        if (isset($_GET['fatal'])) {
            greeter_format(new class {
                public function __toString(): string { trigger_error('conversion stopped', E_USER_ERROR); }
            }, null, null);
            echo 'unreachable';
            return;
        }
        $wrong = [];
        $messages = [];
        foreach ([
            fn() => greeter_format(),
            fn() => greeter_format("bad", null, null, null, 0),
            fn() => greeter_format("\xff", null, null),
            fn() => greeter_format('panic', null, null),
            fn() => greeter_format($failure, null, null),
        ] as $call) {
            try { $call(); }
            catch (Throwable $e) {
                $wrong[] = $e::class;
                $messages[] = $e->getMessage();
            }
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
            'mixed' => [(string)$mixed->getReturnType(), (string)$mixed->getParameters()[0]->getType()],
            'weak' => [greeter_format(5, $alias, null, '2.5'), greeter_format('river', null, 1), $count, greeter_format($label, null, null)],
            'strict' => require dirname(__DIR__) . '/strict.php',
            'throws' => $wrong,
            'messages' => $messages,
        ]);"#,
    )?;
    let format = PhpFunction::new(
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
        .function(PhpFunction::new("greeter_count", [], || 4_i64)?)?
        .function(PhpFunction::new("greeter_finish", [], || ())?)?
        .function(PhpFunction::new(
            "greeter_mixed",
            ["value"],
            |value: PhpValue| value,
        )?)?;

    assert!(
        App::discover(project.path())?
            .function(format)?
            .function(PhpFunction::new("GREETER_FORMAT", [], || ())?)
            .is_err()
    );

    let body = app.get("/").send()?.into_body();
    let mut facts: serde_json::Value = serde_json::from_slice(&body)?;
    let facts = facts.as_object_mut().unwrap();
    let messages = facts.remove("messages").unwrap();
    assert!(
        messages[0]
            .as_str()
            .unwrap()
            .contains("at least 3 arguments")
    );
    assert!(
        messages[1]
            .as_str()
            .unwrap()
            .contains("at most 4 arguments")
    );
    assert!(
        messages[2]
            .as_str()
            .unwrap()
            .contains("Argument #1 ($label) must be valid UTF-8")
    );
    assert_eq!(messages[4], "conversion failed");
    let strict = facts.remove("strict").unwrap();
    for (error, expected) in strict.as_array().unwrap().iter().zip([
        "Argument #1 ($label) must be of type string",
        "Argument #2 ($count) must be of type ?int",
        "Argument #3 ($loud) must be of type ?bool",
    ]) {
        assert!(error.as_str().unwrap().contains(expected), "{error}");
    }
    assert_eq!(strict.as_array().unwrap().len(), 3);
    assert_eq!(
        serde_json::Value::Object(facts.clone()),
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
            "mixed": ["mixed", "mixed"],
            "weak": ["5:5:2.5", "RIVER:0:0", "5", "River:0:0"],
            "throws": ["ArgumentCountError", "ArgumentCountError", "ValueError", "Error", "LogicException"],
        })
    );
    let fatal = app.get("/?fatal=1").send()?;
    assert_ne!(fatal.exit_status(), 0);
    let fatal = String::from_utf8(fatal.into_body())?;
    assert!(!fatal.contains("unreachable"), "{fatal}");
    assert_eq!(app.clone().get("/").send()?.body(), body);
    let runtime = ripht::app::RuntimeIdentity::new(
        ripht_php_sapi::PHP_VERSION,
        format!("sha256:{}", "f".repeat(64)),
    )?;
    assert!(matches!(
        ripht::advanced::app::plan(app, ripht::EnvVars::default(), runtime),
        Err(ripht::Error::Native(
            ripht::PhpNativeError::LinkedWorkerRequired
        ))
    ));
    assert!(App::discover(project.path())?.get("/").send().is_err());
    Ok(())
}
