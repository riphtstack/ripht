//! This program runs again as a worker of its own server, as the worker of a
//! separate PHP build and as a PHP child. Each asks before anything else what
//! it is.

use std::error::Error;
use std::fs;
use std::path::Path;

use ripht::{App, AppServer, PhpBuild};

mod support;

use support::serve_fixture::{request, response_body, stop, write_php_build};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

const PAGE: &str = r"<?php
echo 'a worker';
if (function_exists('ripht_process_run')) {
    $child = ripht_process_run();
    echo ' and ', ripht_fd_read($child['handle'], 64)['data'] ?? 'nothing';
    ripht_process_reap($child['pid']);
}
";

const CHILD: &str = r"<?php
final class Child
{
    public static function main(): int
    {
        ripht_fd_write((int) getenv('RIPHT_CHILD_HANDLE'), 'a child');
        return 0;
    }
}
";

fn main() -> TestResult {
    if ripht::worker::is_worker_or_child() {
        if !ripht::worker::dispatch_with(&app()?)?
            && ripht::advanced::serve::php_worker::is_worker_process()
        {
            ripht::advanced::serve::run_application_worker()?;
        }
        return Ok(());
    }
    for marker in ["RIPHT_WORKER", "RIPHT_CHILD_PROCESS"] {
        assert!(std::env::var_os(marker).is_none(), "{marker} is set");
    }

    let project = tempfile::tempdir()?;
    let build = tempfile::tempdir()?;
    write_app(project.path())?;
    write_php_build(build.path(), &std::env::current_exe()?)?;
    std::env::set_current_dir(project.path())?;

    let linked = if cfg!(feature = "native") {
        "a worker and a child"
    } else {
        "a worker"
    };
    tokio::runtime::Runtime::new()?.block_on(async {
        assert_eq!(page(app()?.serve("127.0.0.1:0")).await?, linked);
        let separate = App::discover(".")?
            .serve("127.0.0.1:0")
            .worker_source(PhpBuild::open(build.path())?);
        assert_eq!(page(separate).await?, "a worker");
        Ok::<_, Box<dyn Error>>(())
    })?;

    #[cfg(not(feature = "native"))]
    assert!(
        std::process::Command::new(std::env::current_exe()?)
            .env("RIPHT_CHILD_PROCESS", "1")
            .status()?
            .success()
    );
    Ok(())
}

fn app() -> TestResult<App> {
    let app = App::discover(".")?;
    #[cfg(feature = "native")]
    let app = {
        use ripht::advanced::extension::{ChildBoot, RuntimeFloorExtension};
        use ripht::extension::ExtensionSet;

        app.extensions(|| ExtensionSet::new().add(RuntimeFloorExtension).build())
            .children(ChildBoot::new("child.php", "Child::main"))
    };
    Ok(app)
}

async fn page(server: AppServer) -> TestResult<String> {
    let server = server.workers(1).start().await?;
    let response = request(server.local_address(), "/").await;
    let control = server.control();
    stop(server, control).await?;
    Ok(String::from_utf8(response_body(&response?)?)?)
}

fn write_app(root: &Path) -> std::io::Result<()> {
    fs::create_dir(root.join("public"))?;
    for (name, source) in [
        ("composer.json", "{}"),
        ("child.php", CHILD),
        ("public/index.php", PAGE),
    ] {
        fs::write(root.join(name), source)?;
    }
    Ok(())
}
