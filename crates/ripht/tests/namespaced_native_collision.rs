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
        project.path().join("public/redeclared.php"),
        r#"<?php
        namespace Acme\Text;
        function slugify(string $text): string { return $text; }
        echo 'compiled';"#,
    )?;
    fs::write(
        project.path().join("public/index.php"),
        r#"<?php
        require __DIR__ . (isset($_GET['guarded']) ? '/guarded.php' : '/redeclared.php');"#,
    )?;
    fs::write(
        project.path().join("public/guarded.php"),
        r#"<?php
        namespace Acme\Text;
        if (!function_exists('Acme\Text\slugify')) {
            function slugify(string $text): string { return $text; }
        }
        echo slugify('Cedar Cable');"#,
    )?;
    let slugify = NativeFunction::new("Acme\\Text\\slugify", ["text"], |text: &str| {
        text.to_lowercase().replace(' ', "-")
    })?;
    let app = App::discover(project.path())?.function(slugify)?;
    let response = app.get("/").send()?;
    assert!(!response.text().contains("compiled"), "{}", response.text());
    assert!(
        response
            .errors()
            .any(|error| error.message.contains("Cannot redeclare")),
        "{:?}",
        response.errors().collect::<Vec<_>>()
    );
    assert_eq!(app.get("/?guarded=1").send()?.text(), "cedar-cable");
    Ok(())
}
