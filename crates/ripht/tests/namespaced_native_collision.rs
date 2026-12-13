#![cfg(all(feature = "native-functions", feature = "app"))]

use std::fs;

use ripht::{App, NativeFunction};

#[test]
fn a_user_function_with_a_namespaced_natives_name_is_refused()
-> Result<(), Box<dyn std::error::Error>> {
    let project = tempfile::tempdir()?;
    fs::write(project.path().join("composer.json"), "{}")?;
    fs::create_dir(project.path().join("public"))?;
    fs::write(
        project.path().join("public/index.php"),
        r#"<?php
        namespace Acme\Text;
        function slugify(string $text): string { return $text; }
        echo 'declared';"#,
    )?;
    let slugify = NativeFunction::new("Acme\\Text\\slugify", ["text"], |text: &str| {
        text.to_owned()
    })?;
    let response = App::discover(project.path())?
        .function(slugify)?
        .get("/")
        .send()?;
    assert!(!response.text().contains("declared"), "{}", response.text());
    assert!(
        response
            .errors()
            .any(|error| error.message.contains("Cannot redeclare")),
        "{:?}",
        response.errors().collect::<Vec<_>>()
    );
    Ok(())
}
