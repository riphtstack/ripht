#![cfg(all(
    feature = "app",
    feature = "ast",
    any(target_os = "macos", target_os = "linux")
))]

use std::fs;

use ripht::App;
use ripht::app::IndexRefresh;
use ripht::ast::DeclarationKind;

#[test]
fn app_index_filters_declarations_and_refreshes_after_file_changes() -> ripht::Result<()> {
    let project = tempfile::tempdir().unwrap();
    fs::write(project.path().join("composer.json"), "{}").unwrap();
    let source = project.path().join("greeter.php");
    fs::write(&source, "<?php class Greeter {} function greet() {}").unwrap();
    let app = App::discover(project.path())?;

    let first = app.index()?;
    assert_eq!(
        first.declarations(DeclarationKind::Class)[0].name,
        "Greeter"
    );
    assert_eq!(
        first.declarations(DeclarationKind::Function)[0].name,
        "greet"
    );
    assert_eq!(
        first.fingerprint(),
        app.index_with(IndexRefresh::Rebuild)?.fingerprint()
    );

    fs::write(&source, "<?php class Greeter {} class Invitation {}").unwrap();
    let next = app.clone().index()?;
    assert_eq!(next.declarations(DeclarationKind::Class).len(), 2);
    assert!(next.declarations(DeclarationKind::Function).is_empty());
    assert!(next.generation() > first.generation());
    Ok(())
}
