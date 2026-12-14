#![cfg(all(feature = "native-functions", feature = "app"))]

use std::fs;

use ripht::{App, NativeFunction};

#[test]
fn a_namespaced_native_answers_from_global_and_namespaced_code()
-> Result<(), Box<dyn std::error::Error>> {
    let project = tempfile::tempdir()?;
    fs::write(project.path().join("composer.json"), "{}")?;
    fs::create_dir(project.path().join("public"))?;
    fs::write(
        project.path().join("public/namespaced.php"),
        r#"<?php
        namespace Acme\Text;
        return slugify('Pine Pumps');"#,
    )?;
    fs::write(
        project.path().join("public/imported.php"),
        r#"<?php
        use function Acme\Text\slugify;
        return slugify('Maple Metal');"#,
    )?;
    fs::write(
        project.path().join("public/other.php"),
        r#"<?php
        namespace Other;
        try {
            slugify('x');
        } catch (\Error $error) {
            return $error->getMessage();
        }"#,
    )?;
    fs::write(
        project.path().join("public/index.php"),
        r#"<?php
        $reflected = new ReflectionFunction('Acme\Text\slugify');
        echo json_encode([
            'global' => \Acme\Text\slugify('Cedar Cable'),
            'namespaced' => require __DIR__ . '/namespaced.php',
            'imported' => require __DIR__ . '/imported.php',
            'upper' => \ACME\TEXT\SLUGIFY('A B'),
            'other' => require __DIR__ . '/other.php',
            'exists' => function_exists('Acme\Text\slugify'),
            'case' => function_exists('\acme\TEXT\Slugify'),
            'namespace' => $reflected->getNamespaceName(),
            'short' => $reflected->getShortName(),
            'internal' => $reflected->isInternal(),
        ]);"#,
    )?;
    let slugify = NativeFunction::new("Acme\\Text\\slugify", ["text"], |text: &str| {
        text.to_lowercase().replace(' ', "-")
    })?;
    let response = App::discover(project.path())?
        .function(slugify)?
        .get("/")
        .send()?;
    let facts: serde_json::Value = serde_json::from_slice(response.body())?;
    assert_eq!(
        facts,
        serde_json::json!({
            "global": "cedar-cable",
            "namespaced": "pine-pumps",
            "imported": "maple-metal",
            "upper": "a-b",
            "other": "Call to undefined function Other\\slugify()",
            "exists": true,
            "case": true,
            "namespace": "Acme\\Text",
            "short": "slugify",
            "internal": true,
        })
    );
    Ok(())
}
