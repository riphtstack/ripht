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
        project.path().join("public/index.php"),
        r#"<?php
        echo json_encode([
            'global' => \Acme\Text\slugify('Cedar Cable'),
            'namespaced' => require __DIR__ . '/namespaced.php',
            'exists' => function_exists('Acme\Text\slugify'),
            'case' => function_exists('acme\text\SLUGIFY'),
            'reflected' => (new ReflectionFunction('Acme\Text\slugify'))->getNamespaceName(),
            'internal' => (new ReflectionFunction('Acme\Text\slugify'))->isInternal(),
        ]);"#,
    )?;
    let slugify = NativeFunction::new("Acme\\Text\\slugify", ["text"], |text: &str| {
        text.to_lowercase().replace(' ', "-")
    })?;
    let response = App::discover(project.path())?
        .function(slugify)?
        .get("/")
        .send()?;
    assert_eq!(
        response.text(),
        r#"{"global":"cedar-cable","namespaced":"pine-pumps","exists":true,"case":true,"reflected":"Acme\\Text","internal":true}"#
    );
    Ok(())
}
