#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn main() {}

#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::fs;

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn main() -> ripht::Result<()> {
    use ripht::App;
    use ripht::app::IndexRefresh;
    use ripht::ast::DeclarationKind;

    let project = tempfile::tempdir().unwrap();
    fs::write(project.path().join("composer.json"), "{}").unwrap();
    let source = project.path().join("greeter.php");
    fs::write(&source, "<?php class Greeter {} function greet() {}").unwrap();
    let app = App::discover(project.path())?;

    let first = app.index()?;
    assert_eq!(
        first.declarations_of_kind(DeclarationKind::Class)[0].name,
        "Greeter"
    );
    assert_eq!(
        first.declarations_of_kind(DeclarationKind::Function)[0].name,
        "greet"
    );
    assert_eq!(
        first.fingerprint(),
        app.index_with(IndexRefresh::Rebuild)?.fingerprint()
    );

    fs::write(&source, "<?php class Greeter {} class Invitation {}").unwrap();
    let next = app.clone().index()?;
    assert_eq!(next.declarations_of_kind(DeclarationKind::Class).len(), 2);
    assert!(
        next.declarations_of_kind(DeclarationKind::Function)
            .is_empty()
    );
    assert!(next.revision() > first.revision());

    // SAFETY: the source-only test runs from a single-threaded main.
    let child = unsafe { libc::fork() };
    assert!(child >= 0, "{}", std::io::Error::last_os_error());
    if child == 0 {
        let indexed = (|| {
            let first = app.index()?;
            fs::write(&source, "<?php class Greeter {}").unwrap();
            let refreshed = app.index()?;
            Ok::<bool, ripht::Error>(
                first.declarations_of_kind(DeclarationKind::Class).len() == 2
                    && refreshed.declarations_of_kind(DeclarationKind::Class).len() == 1
                    && refreshed.revision() > first.revision()
                    && app.index()?.revision() == refreshed.revision(),
            )
        })()
        .unwrap_or(false);
        // SAFETY: the child returns its result without dropping the parent's fixture.
        unsafe { libc::_exit(i32::from(!indexed)) };
    }
    let mut status = 0;
    // SAFETY: status is writable and child is the pid returned by fork.
    assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
    assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);
    Ok(())
}
