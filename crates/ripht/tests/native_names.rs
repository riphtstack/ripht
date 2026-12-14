#![cfg(all(feature = "native-functions", feature = "app"))]

use std::fs;

use ripht::{App, NativeFunction, NativeFunctionError, NativeNamespace, PhpValue};

#[test]
fn names_php_could_not_declare_are_refused() {
    for name in [
        "namespace\\f",
        "NAMESPACE\\f",
        "Acme\\\\f",
        "Acme\\",
        "Acme\\list",
    ] {
        assert!(
            matches!(
                NativeFunction::new(name, [], || ()),
                Err(NativeFunctionError::Name(refused)) if refused == name
            ),
            "{name}"
        );
    }
}

#[test]
fn one_leading_separator_is_dropped() -> Result<(), NativeFunctionError> {
    let function = NativeFunction::new("\\Acme\\f", [], || ())?;

    assert_eq!(function.name(), "Acme\\f");
    assert_eq!(function.namespace(), Some("Acme"));
    assert_eq!(NativeFunction::new("f", [], || ())?.namespace(), None);
    assert!(NativeFunction::new("\\\\Acme\\f", [], || ()).is_err());
    Ok(())
}

#[test]
fn parameter_names_follow_php_variable_names() -> Result<(), NativeFunctionError> {
    NativeFunction::new("f", ["ñame", "class", "This"], |_: i64, _: i64, _: i64| ())?;

    for name in ["a\\b", "2nd", "", "this"] {
        assert!(
            matches!(
                NativeFunction::new("f", [name], |_: i64| ()),
                Err(NativeFunctionError::Parameter(refused)) if refused == name
            ),
            "{name}"
        );
    }
    Ok(())
}

#[test]
fn a_namespace_prefixes_its_functions() -> Result<(), NativeFunctionError> {
    let text = NativeNamespace::new("\\Pine\\Pumps\\Native")?;
    let slugify = text.function("slugify", ["text"], |text: &str| text.to_lowercase())?;

    assert_eq!(slugify.name(), "Pine\\Pumps\\Native\\slugify");
    assert_eq!(slugify.namespace(), Some("Pine\\Pumps\\Native"));
    assert!(matches!(
        text.function("a\\b", [], || ()),
        Err(NativeFunctionError::Name(_))
    ));
    assert!(matches!(
        NativeNamespace::new("Pine\\"),
        Err(NativeFunctionError::Namespace(_))
    ));
    NativeNamespace::new("Pine\\List")?;
    Ok(())
}

#[test]
fn the_declaration_reads_as_a_php_stub() -> Result<(), NativeFunctionError> {
    let format = NativeFunction::new(
        "Cedar\\Cable\\format",
        ["label", "count", "weight"],
        |label: &str, _: Option<i64>, _: Option<f64>| label.to_owned(),
    )?
    .default_null(["weight"])?;
    let mixed = NativeFunction::new("mixed", ["value"], |value: Option<PhpValue>| {
        value.unwrap_or(PhpValue::Null)
    })?
    .default_null(["value"])?;

    assert_eq!(
        format.php_declaration(),
        "function format(string $label, ?int $count, ?float $weight = null): string {}"
    );
    assert_eq!(
        mixed.php_declaration(),
        "function mixed(mixed $value = null): mixed {}"
    );
    assert_eq!(
        NativeFunction::new("finish", [], || ())?.php_declaration(),
        "function finish(): void {}"
    );
    Ok(())
}

#[test]
fn functions_stop_at_the_first_refusal() -> Result<(), Box<dyn std::error::Error>> {
    let project = tempfile::tempdir()?;
    fs::write(project.path().join("composer.json"), "{}")?;
    fs::create_dir(project.path().join("public"))?;
    let maple = NativeNamespace::new("Maple\\Metal")?;
    let added = App::discover(project.path())?.functions([
        maple.function("weigh", [], || 1_i64)?,
        maple.function("WEIGH", [], || 2_i64)?,
    ]);

    assert!(matches!(
        added,
        Err(NativeFunctionError::Duplicate(name)) if name == "Maple\\Metal\\WEIGH"
    ));
    Ok(())
}
