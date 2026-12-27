//! `App::transform` in served workers: plain linked workers, extension workers
//! and their PHP children, and the hosts that refuse an app with transforms.
//!
//! Each scenario runs in a child of this binary, which linked workers and PHP
//! children re-execute.

use std::error::Error;
use std::fs;
use std::path::Path;
use std::process::Command;

use ripht::advanced::extension::{ForkBoot, RuntimeFloorExtension};
use ripht::extension::{ExtensionError, ExtensionSet, RegisteredExtensions};
use ripht::{App, Edit, PhpBuild, PhpFunction, PhpFunctionError, Rejection, SourceFile, Transform};

mod support;

use support::serve_fixture::{request, response_body, stop, write_runtime_bundle};

const SCENARIO: &str = "--transform-scenario";

/// Writes `hello` over the word `ORIGINAL`, and refuses `eval`.
struct Greet {
    version: u32,
}

impl Transform for Greet {
    fn name(&self) -> &str {
        "greet"
    }

    fn version(&self) -> u32 {
        self.version
    }

    fn transform(&self, file: &SourceFile<'_>) -> Result<Vec<Edit>, Rejection> {
        let text = file.text().unwrap_or_default();

        if let Some(offset) = text.find("eval(") {
            return Err(Rejection::at(file.line_of(offset), "eval() is not allowed"));
        }

        Ok(text
            .match_indices("ORIGINAL")
            .map(|(start, word)| Edit::replace(start..start + word.len(), "hello"))
            .collect())
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    if std::env::var_os("RIPHT_FORK_CHILD").is_some() {
        ripht::worker::dispatch_with(&app_with_children()?)?;
        return Err("a PHP child ends in dispatch_with".into());
    }
    let args = std::env::args().collect::<Vec<_>>();
    if args.get(1).is_some_and(|arg| arg == SCENARIO) {
        println!("{}", scenario(&args[2])?);
        return Ok(());
    }

    let project = tempfile::tempdir()?;
    write_app(project.path())?;

    let served = "hello, greet: eval() is not allowed on line 3";
    let mut scenarios = vec![
        ("linked", served),
        ("extension", served),
        ("send-then-serve", served),
        ("send-then-serve-with-a-function", served),
        ("send-then-transform", ADDED_AFTER_SEND),
        ("send-then-transform-with-a-function", ADDED_AFTER_SEND),
        ("mismatch", MISMATCH),
        ("bundled", LINKED_ONLY),
        ("plan", LINKED_ONLY),
    ];
    // PHP children report over an inherited descriptor.
    if cfg!(unix) {
        scenarios.push(("children", "hello from a child"));
    }
    for (name, expected) in scenarios {
        assert_eq!(run(project.path(), name)?, expected, "scenario {name}");
    }

    Ok(())
}

const LINKED_ONLY: &str = "serve this app with a linked worker to run its transforms";
const ADDED_AFTER_SEND: &str = "PHP host runtime failed: PHP worker failed to start: PHP in this \
     process compiles files with no transforms, and this app has the transform greet@1; run apps \
     with different transforms in separate processes";
const MISMATCH: &str = "PHP host runtime failed: worker extension mismatch: expected \
     \"transforms:greet@1\", reported \"transforms:greet@2\". Register the same App::function, \
     App::class, App::extensions and App::children, and the same App::transform calls in the same \
     order, in every process before run() or dispatch_with(&app).";

fn run(project: &Path, name: &str) -> Result<String, Box<dyn Error>> {
    let output = Command::new(std::env::current_exe()?)
        .args([SCENARIO, name])
        .current_dir(project)
        .output()?;
    let stdout = String::from_utf8(output.stdout)?;
    assert!(
        output.status.success(),
        "scenario {name} failed: {stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(stdout.trim_end().to_owned())
}

fn scenario(name: &str) -> Result<String, Box<dyn Error>> {
    match name {
        "linked" => serve(app()?.transform(Greet { version: 1 }), "/"),
        "extension" => serve(
            app()?.transform(Greet { version: 1 }).extensions(floor),
            "/",
        ),
        "send-then-serve" => send_then_serve(app()?.transform(Greet { version: 1 })),
        "send-then-serve-with-a-function" => {
            send_then_serve(app()?.function(visitor()?)?.transform(Greet { version: 1 }))
        }
        "send-then-transform" => send_then_transform(app()?),
        "send-then-transform-with-a-function" => send_then_transform(app()?.function(visitor()?)?),
        "children" => serve(app_with_children()?, "/child"),
        "mismatch" => {
            let version = match ripht::advanced::serve::is_worker_process() {
                true => 2,
                false => 1,
            };
            refusal(serve(app()?.transform(Greet { version }), "/"))
        }
        "bundled" => {
            let runtime = Path::new("runtime");
            write_runtime_bundle(runtime, &std::env::current_exe()?)?;
            let app = app()?.transform(Greet { version: 1 });
            refusal(serve_with(app, Some(PhpBuild::open(runtime)?), "/"))
        }
        "plan" => {
            let planned = ripht::advanced::app::plan(
                app()?.transform(Greet { version: 1 }),
                ripht::EnvVars::builder().build()?,
                ripht::app::RuntimeIdentity::new(
                    ripht::execution::PHP_VERSION,
                    format!("sha256:{}", "f".repeat(64)),
                )?,
            );
            refusal(planned.map(|_| "planned".to_owned()).map_err(Into::into))
        }
        _ => Err(format!("unknown scenario {name}").into()),
    }
}

/// The request runs in the worker too, which executes the same `main`.
fn send_then_serve(app: App) -> Result<String, Box<dyn Error>> {
    let sent = app.get("/").send()?.text();
    let served = serve(app, "/")?;
    assert_eq!(sent, served);
    Ok(served)
}

fn send_then_transform(app: App) -> Result<String, Box<dyn Error>> {
    let _ = app.get("/").send()?;
    refusal(serve(app.transform(Greet { version: 1 }), "/"))
}

fn visitor() -> Result<PhpFunction, PhpFunctionError> {
    PhpFunction::new("visitor", [], || "Ana".to_owned())
}

fn refusal(outcome: Result<String, Box<dyn Error>>) -> Result<String, Box<dyn Error>> {
    match outcome {
        Ok(outcome) => Err(format!("the app was accepted: {outcome}").into()),
        Err(error) => Ok(error.to_string()),
    }
}

fn app() -> Result<App, Box<dyn Error>> {
    // A worker starts in the app's own directory.
    let root = if Path::new("app").is_dir() {
        "app"
    } else {
        "."
    };
    Ok(App::discover(std::path::absolute(root)?)?)
}

fn app_with_children() -> Result<App, Box<dyn Error>> {
    Ok(app()?
        .transform(Greet { version: 1 })
        .extensions(floor)
        .children(ForkBoot::autoload("Task.php").entry("Task::run")))
}

fn floor() -> Result<RegisteredExtensions, ExtensionError> {
    ExtensionSet::default()
        .extension(RuntimeFloorExtension)
        .build()
}

fn serve(app: App, path: &str) -> Result<String, Box<dyn Error>> {
    serve_with(app, None, path)
}

fn serve_with(app: App, build: Option<PhpBuild>, path: &str) -> Result<String, Box<dyn Error>> {
    // A worker reports on stderr: its stdout is the application's output.
    match ripht::worker::dispatch_with(&app) {
        Ok(true) => std::process::exit(0),
        Ok(false) => {}
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(1);
        }
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async move {
            let mut server = app.serve("127.0.0.1:0").workers(1);
            if let Some(build) = build {
                server = server.worker_source(build);
            }
            let server = server.start().await?;
            let address = server.local_address();
            let control = server.control();
            let response = request(address, path).await;
            stop(server, control).await?;
            Ok(String::from_utf8(response_body(&response?)?)?)
        })
}

fn write_app(project: &Path) -> std::io::Result<()> {
    let app = project.join("app");
    fs::create_dir_all(app.join("public"))?;
    for (name, source) in [
        ("composer.json", "{}"),
        (
            "public/index.php",
            r#"<?php
if ($_SERVER['REQUEST_URI'] === '/child') {
    $child = ripht_process_run();
    if (!$child['ok']) {
        exit(json_encode($child));
    }
    echo ripht_fd_read($child['handle'], 64)['data'];
    ripht_process_reap($child['pid']);
    exit;
}
try {
    require __DIR__ . '/../Report.php';
} catch (CompileError $error) {
    echo 'ORIGINAL, ', $error->getMessage(), ' on line ', $error->getLine();
}
"#,
        ),
        ("Report.php", "<?php\n\neval('return 1;');\n"),
        (
            "Task.php",
            r#"<?php
final class Task
{
    public static function run(): int
    {
        ripht_fd_write((int) getenv('RIPHT_FORK_CHILD_HANDLE'), 'ORIGINAL from a child');
        return 0;
    }
}
"#,
        ),
    ] {
        fs::write(app.join(name), source)?;
    }
    Ok(())
}
