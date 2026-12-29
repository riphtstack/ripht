//! An engine that started without the tracer cannot trace later.

use std::error::Error;
use std::fs;

use ripht::App;
use ripht::execution::{TraceError, TracePatterns};

fn main() -> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    fs::write(project.path().join("composer.json"), "{}")?;
    fs::create_dir(project.path().join("public"))?;
    fs::write(project.path().join("public/index.php"), "<?php echo 'ok';")?;

    let app = App::discover(project.path())?;
    assert_eq!(app.get("/").send()?.text(), "ok");

    let traced = app
        .trace(TracePatterns::new().include("strlen"))
        .get("/")
        .send();
    assert!(
        matches!(traced, Err(ripht::Error::Trace(TraceError::NotRegistered))),
        "{traced:?}"
    );
    Ok(())
}
