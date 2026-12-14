#![cfg(all(feature = "native-functions", feature = "app"))]

use std::fs;

use ripht::{App, NativeFunction};
use ripht_php_sapi::SapiError;

#[test]
fn a_native_named_like_a_namespaced_builtin_fails_startup() -> Result<(), Box<dyn std::error::Error>>
{
    let project = tempfile::tempdir()?;
    fs::write(project.path().join("composer.json"), "{}")?;
    fs::create_dir(project.path().join("public"))?;
    fs::write(
        project.path().join("public/index.php"),
        "<?php echo 'started';",
    )?;
    let imported = NativeFunction::new("Dom\\import_simplexml", [], || ())?;
    let sent = App::discover(project.path())?
        .function(imported)?
        .get("/")
        .send();
    match sent {
        Err(ripht::Error::Initialization(SapiError::NativeFunctionCollision { name })) => {
            assert_eq!(name, "Dom\\import_simplexml")
        }
        other => panic!("expected a collision with dom's function, got {other:?}"),
    }
    Ok(())
}
