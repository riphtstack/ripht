#![cfg(all(feature = "native", feature = "app"))]

use std::fs;

use ripht::{App, PhpFunction, PhpNamespace, PhpNativeError, PhpValue};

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
                PhpFunction::new(name, [], || ()),
                Err(PhpNativeError::InvalidFunction(refused)) if refused == name
            ),
            "{name}"
        );
    }
}

#[test]
fn one_leading_separator_is_dropped() -> Result<(), PhpNativeError> {
    let function = PhpFunction::new("\\Acme\\f", [], || ())?;

    assert_eq!(function.name(), "Acme\\f");
    assert_eq!(function.namespace(), Some("Acme"));
    assert_eq!(PhpFunction::new("f", [], || ())?.namespace(), None);
    assert!(PhpFunction::new("\\\\Acme\\f", [], || ()).is_err());
    Ok(())
}

#[test]
fn parameter_names_follow_php_variable_names() -> Result<(), PhpNativeError> {
    PhpFunction::new("f", ["ñame", "class", "This"], |_: i64, _: i64, _: i64| ())?;

    for name in ["a\\b", "2nd", "", "this"] {
        assert!(
            matches!(
                PhpFunction::new("f", [name], |_: i64| ()),
                Err(PhpNativeError::InvalidParameter(refused)) if refused == name
            ),
            "{name}"
        );
    }
    Ok(())
}

#[test]
fn a_namespace_prefixes_its_functions() -> Result<(), PhpNativeError> {
    let php = PhpNamespace::new("\\Pine\\Pumps\\Native")?;
    let slugify = php.function("slugify", ["text"], |text: &str| text.to_lowercase())?;

    assert_eq!(slugify.name(), "Pine\\Pumps\\Native\\slugify");
    assert_eq!(slugify.namespace(), Some("Pine\\Pumps\\Native"));
    assert!(matches!(
        php.function("a\\b", [], || ()),
        Err(PhpNativeError::InvalidFunction(_))
    ));
    assert!(matches!(
        PhpNamespace::new("Pine\\"),
        Err(PhpNativeError::InvalidNamespace(_))
    ));
    PhpNamespace::new("Pine\\List")?;
    Ok(())
}

#[test]
fn the_declaration_reads_as_a_php_stub() -> Result<(), PhpNativeError> {
    let format = PhpFunction::new(
        "Cedar\\Cable\\format",
        ["label", "count", "weight"],
        |label: &str, _: Option<i64>, _: Option<f64>| label.to_owned(),
    )?
    .default_null(["weight"])?;
    let mixed = PhpFunction::new("mixed", ["value"], |value: Option<PhpValue>| {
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
        PhpFunction::new("finish", [], || ())?.php_declaration(),
        "function finish(): void {}"
    );
    Ok(())
}

#[test]
fn functions_stop_at_the_first_refusal() -> Result<(), Box<dyn std::error::Error>> {
    let project = tempfile::tempdir()?;
    fs::write(project.path().join("composer.json"), "{}")?;
    fs::create_dir(project.path().join("public"))?;
    let php = PhpNamespace::new("Maple\\Metal")?;
    let added = App::discover(project.path())?.functions([
        php.function("weigh", [], || 1_i64)?,
        php.function("WEIGH", [], || 2_i64)?,
    ]);

    assert!(matches!(
        added,
        Err(PhpNativeError::DuplicateFunction(name)) if name == "Maple\\Metal\\WEIGH"
    ));
    Ok(())
}
