#![cfg(all(feature = "native-functions", feature = "app"))]

use std::fs;

use ripht::{App, PhpNamespace};

#[test]
fn a_class_php_already_declares_is_refused_at_startup() -> Result<(), Box<dyn std::error::Error>> {
    let project = tempfile::tempdir()?;
    fs::write(project.path().join("composer.json"), "{}")?;
    fs::create_dir(project.path().join("public"))?;
    fs::write(
        project.path().join("public/index.php"),
        "<?php echo 'started';",
    )?;
    let randomizer = PhpNamespace::new("Random")?
        .class::<()>("Randomizer")?
        .static_method("seed", [], || 7_i64)?;
    let app = App::discover(project.path())?.class(randomizer)?;

    let error = app.get("/").send().expect_err("startup refuses the class");
    assert!(
        error
            .to_string()
            .contains("\"Random\\\\Randomizer\" shares a name with a class PHP already declares"),
        "{error}"
    );
    Ok(())
}
