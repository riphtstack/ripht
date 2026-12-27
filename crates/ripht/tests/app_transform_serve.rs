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
use ripht::{
    App, AppServer, Edit, PhpBuild, PhpFunction, PhpFunctionError, ProcessModel, Rejection,
    SourceFile, Transform,
};

mod support;

use support::serve_fixture::{request, response_body, stop, write_runtime_bundle};

const SCENARIO: &str = "--transform-scenario";
/// Set for a PHP child whose app has another transform than its worker's.
const OTHER_CHILD: &str = "RIPHT_TEST_OTHER_CHILD";

/// Writes `greeting` over the word `ORIGINAL`, and refuses `eval`.
struct Greet {
    greeting: &'static str,
}

const HELLO: Greet = Greet { greeting: "hello" };

impl Transform for Greet {
    fn name(&self) -> &str {
        "greet"
    }

    fn cache_key(&self) -> String {
        self.greeting.into()
    }

    fn transform(&self, file: &SourceFile<'_>) -> Result<Vec<Edit>, Rejection> {
        let text = file.text().unwrap_or_default();

        if let Some(offset) = text.find("eval(") {
            return Err(Rejection::at(file.line_of(offset), "eval() is not allowed"));
        }

        Ok(text
            .match_indices("ORIGINAL")
            .map(|(start, word)| Edit::replace(start..start + word.len(), self.greeting))
            .collect())
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    if std::env::var_os("RIPHT_FORK_CHILD").is_some() {
        let greeting = match std::env::var_os(OTHER_CHILD) {
            Some(_) => "goodbye",
            None => "hello",
        };
        ripht::worker::dispatch_with(&app_with_children(Greet { greeting })?)?;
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
        ("executed-workers", served),
        ("extension", served),
        ("send-then-serve", served),
        ("send-then-serve-with-a-function", served),
        ("send-then-transform", ADDED_AFTER_SEND),
        ("send-then-transform-with-a-function", ADDED_AFTER_SEND),
        ("mismatch", MISMATCH),
        ("bundled", LINKED_ONLY),
        ("plan", LINKED_ONLY),
    ];
    // A worker's PHP children are tested on Unix only, as in `app_extensions_serve`.
    if cfg!(unix) {
        scenarios.push(("children", "hello from a child"));
        scenarios.push(("children-mismatch", "exit 98"));
    }
    for (name, expected) in scenarios {
        assert_eq!(run(project.path(), name)?, expected, "scenario {name}");
    }

    Ok(())
}

const LINKED_ONLY: &str = "serve this app with a linked worker to run its transforms";
const ADDED_AFTER_SEND: &str = "PHP host runtime failed: PHP worker failed to start: PHP in this \
     process compiles files with no transforms, and this app has the transform greet@hello; run apps \
     with different transforms in separate processes";
const CHILD_MISMATCH: &str = "ripht fork child refused to boot: compile transforms: this child has \
     [greet@goodbye], and the process that started it [greet@hello]";
const MISMATCH: &str = "PHP host runtime failed: worker extension mismatch: expected \
     \"transforms:greet@hello\", reported \"transforms:greet@goodbye\". Register the same App::function, \
     App::class, App::extensions and App::children, and the same App::transform calls in the same \
     order, in every process before run() or dispatch_with(&app).";

fn run(project: &Path, name: &str) -> Result<String, Box<dyn Error>> {
    let mut command = Command::new(std::env::current_exe()?);
    command.args([SCENARIO, name]).current_dir(project);
    if name == "children-mismatch" {
        command.env(OTHER_CHILD, "1");
    }
    let output = command.output()?;
    let stdout = String::from_utf8(output.stdout)?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "scenario {name} failed: {stdout}{stderr}",
    );
    if name == "children-mismatch" {
        assert!(stderr.contains(CHILD_MISMATCH), "{stderr}");
    }
    Ok(stdout.trim_end().to_owned())
}

fn scenario(name: &str) -> Result<String, Box<dyn Error>> {
    match name {
        "linked" => serve(app()?.transform(HELLO), "/"),
        "executed-workers" => serve_with(
            app()?.transform(HELLO),
            |server| server.process_model(ProcessModel::Exec),
            "/",
        ),
        "extension" => serve(app()?.transform(HELLO).extensions(floor), "/"),
        "send-then-serve" => send_then_serve(app()?.transform(HELLO)),
        "send-then-serve-with-a-function" => {
            send_then_serve(app()?.function(visitor()?)?.transform(HELLO))
        }
        "send-then-transform" => send_then_transform(app()?),
        "send-then-transform-with-a-function" => send_then_transform(app()?.function(visitor()?)?),
        "children" | "children-mismatch" => serve(app_with_children(HELLO)?, "/child"),
        "mismatch" => {
            let greeting = match ripht::advanced::serve::is_worker_process() {
                true => "goodbye",
                false => "hello",
            };
            refusal(serve(app()?.transform(Greet { greeting }), "/"))
        }
        "bundled" => {
            let runtime = Path::new("runtime");
            write_runtime_bundle(runtime, &std::env::current_exe()?)?;
            let build = PhpBuild::open(runtime)?;
            refusal(serve_with(
                app()?.transform(HELLO),
                |server| server.worker_source(build),
                "/",
            ))
        }
        "plan" => {
            let planned = ripht::advanced::app::plan(
                app()?.transform(HELLO),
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
    refusal(serve(app.transform(HELLO), "/"))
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

fn app_with_children(transform: Greet) -> Result<App, Box<dyn Error>> {
    Ok(app()?
        .transform(transform)
        .extensions(floor)
        .children(ForkBoot::autoload("Task.php").entry("Task::run")))
}

fn floor() -> Result<RegisteredExtensions, ExtensionError> {
    ExtensionSet::default()
        .extension(RuntimeFloorExtension)
        .build()
}

fn serve(app: App, path: &str) -> Result<String, Box<dyn Error>> {
    serve_with(app, |server| server, path)
}

fn serve_with(
    app: App,
    configure: impl FnOnce(AppServer) -> AppServer,
    path: &str,
) -> Result<String, Box<dyn Error>> {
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
            let server = configure(app.serve("127.0.0.1:0").workers(1))
                .start()
                .await?;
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
    $reply = ripht_fd_read($child['handle'], 64)['data'] ?? '';
    $ended = ripht_process_reap($child['pid']);
    echo $reply ?: "exit {$ended['exit']}";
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
