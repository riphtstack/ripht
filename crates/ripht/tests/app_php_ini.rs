//! Engine-start INI from `[php.ini]` and `App::php_ini`, in-process and in
//! linked plain, linked extension and bundled workers.
//!
//! PHP starts once per process, so each scenario runs in a child of this
//! binary; linked workers re-execute the child, and a bundled worker is this
//! binary with no arguments.

use std::error::Error;
use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::process::Command;

use ripht::extension::{
    Capability, Extension, ExtensionDescriptor, ExtensionError, ExtensionName, ExtensionRegistry,
    ExtensionSet, ExtensionVersion,
};
use ripht::{App, HeldStreams, PhpBuild, PhpFunction};

mod support;

use support::serve_fixture::{request, response_body, stop, write_php_build};

const SCENARIO: &str = "--php-ini-scenario";

const STARTED_EARLY: &str = "this program configured or started PHP before serving, so PHP cannot take the app's settings: call ripht::worker::dispatch_with(&app) first";

/// Set on a bundled worker that stands in for one an earlier Ripht made: it
/// does not take this host's worker token and exits before its handshake.
const EARLIER_WORKER_ENV: &str = "ACME_EARLIER_WORKER";

fn main() -> Result<(), Box<dyn Error>> {
    let args = std::env::args().collect::<Vec<_>>();
    if args.len() == 1 && ripht::advanced::serve::worker::is_worker_process() {
        if std::env::var_os(EARLIER_WORKER_ENV).is_some() {
            eprintln!("Usage: ripht [OPTIONS] <COMMAND>");
            std::process::exit(2);
        }
        assert!(
            !ripht_php_worker::is_trace_observer_requested(),
            "no app here selects calls to trace"
        );
        ripht::advanced::serve::run_application_worker()?;
        return Ok(());
    }
    if args.get(1).is_some_and(|arg| arg == SCENARIO) {
        let outcome = match scenario(&args[2]) {
            Ok(outcome) => outcome,
            Err(error) => format!("error: {}", chain(error.as_ref())),
        };
        println!("{outcome}");
        return Ok(());
    }

    let project = tempfile::tempdir()?;
    write_app(project.path())?;

    let in_process = [
        ("in-process", "64M|1000|1"),
        ("rust-override", "96M|1000|1"),
        ("errors-hidden", "0"),
        ("phprc", "64M|1234|1"),
        ("conflict", "64M|1000|1;refused;64M|1000|1"),
        ("linked", "64M|1000|1"),
        ("linked-phprc", "64M|1234|0"),
        ("extension", "64M|1000|1"),
        ("bundled", "64M|1000|1"),
        ("bundled-phprc", "64M|1234|0"),
        ("linked-after-send", "64M|1000|1"),
        ("linked-after-send-phprc", "64M|1234|0"),
    ];
    for (name, expected) in in_process {
        assert_eq!(run(project.path(), name)?, expected, "scenario {name}");
    }

    for (name, needles) in [
        ("unknown", &["memory_limt", "App::php_ini"][..]),
        ("traced-unknown", &["memory_limt", "App::php_ini"]),
        ("php-already-started", &["error: PHP initialization"]),
        (
            "php-already-started-function",
            &["error: PHP could not register the application functions: PHP initialization"],
        ),
        ("linked-unknown", &["memory_limt", "App::php_ini"]),
        (
            "unreadable",
            &["cannot read", "\"error_log\" from App::php_ini"],
        ),
        (
            "unreadable-config",
            &["cannot read", "\"error_log\" from ripht.toml line 2"],
        ),
        (
            "traced-unreadable",
            &["cannot read", "\"error_log\" from ripht.toml line 2"],
        ),
        (
            "linked-unreadable",
            &["cannot read", "\"error_log\" from ripht.toml line 2"],
        ),
        (
            "extension-unreadable",
            &["cannot read", "\"error_log\" from ripht.toml line 2"],
        ),
        (
            "bundled-unreadable",
            &["cannot read", "\"error_log\" from ripht.toml line 2"],
        ),
        (
            "linked-with-other-ini-after-send",
            &["other INI entries", "\"memory_limit\""],
        ),
        (
            "held-streams-after-send",
            &[
                "this app sent a request before serving, so PHP cannot hold streams: call ripht::worker::dispatch_with(&app) before the first send()",
            ],
        ),
        ("linked-after-start", &[STARTED_EARLY]),
        ("linked-after-run", &[STARTED_EARLY]),
        ("extension-after-run", &[STARTED_EARLY]),
        ("plan-without-config", &["configuration"]),
        (
            "earlier-bundle",
            &[
                concat!(
                    "a worker built with a Ripht version other than ",
                    env!("CARGO_PKG_VERSION"),
                    " also exits this way. If the PHP build came from another Ripht version"
                ),
                "rebuild it with this Ripht",
            ],
        ),
    ] {
        let outcome = run(project.path(), name)?;
        assert!(outcome.starts_with("error: "), "scenario {name}: {outcome}");
        for needle in needles {
            assert!(outcome.contains(needle), "scenario {name}: {outcome}");
        }
    }

    Ok(())
}

fn run(project: &Path, name: &str) -> Result<String, Box<dyn Error>> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args([SCENARIO, name])
        .current_dir(project)
        .env_remove("PHPRC")
        .env_remove("PHP_INI_SCAN_DIR")
        .env_remove(EARLIER_WORKER_ENV);
    if name.ends_with("phprc") {
        command.env("PHPRC", project.join("php.ini"));
    }
    let output = command.output()?;
    let stdout = String::from_utf8(output.stdout)?;
    assert!(
        output.status.success(),
        "scenario {name} failed: {stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(stdout.trim_end().to_owned())
}

fn scenario(name: &str) -> Result<String, Box<dyn Error>> {
    let app = App::discover("app")?;
    let unreadable = App::discover("unreadable")?;
    match name {
        "in-process" | "phprc" => Ok(body(&app.load_config()?)?),
        "rust-override" => body(&app.php_ini("memory_limit", "96M").load_config()?),
        "errors-hidden" => {
            fs::create_dir_all("errors-hidden/public")?;
            fs::write("errors-hidden/composer.json", "{}")?;
            fs::write(
                "errors-hidden/public/index.php",
                "<?php echo ini_get('display_errors');",
            )?;
            body(&App::discover("errors-hidden")?.php_ini("display_errors", "0"))
        }
        "unknown" => refused(&app.php_ini("memory_limt", "1G")),
        "traced-unknown" => refused(
            &app.php_ini("memory_limt", "1G")
                .trace(ripht::execution::TracePatterns::new().include("strlen")),
        ),
        "unreadable" => refused(&app.php_ini("error_log", "/logs/a(1)")),
        "unreadable-config" => refused(&unreadable.load_config()?),
        "traced-unreadable" => refused(
            &unreadable
                .load_config()?
                .trace(ripht::execution::TracePatterns::new().include("strlen")),
        ),
        "linked-unreadable" => serve(unreadable.load_config()?),
        "extension-unreadable" => serve(unreadable.load_config()?.extensions(jobs)),
        "php-already-started" | "php-already-started-function" => {
            ripht::Engine::start()?;
            let mut app = app.load_config()?;
            if name == "php-already-started-function" {
                app = app.function(PhpFunction::new("answer", [], || 42_i64)?)?;
            }
            refused(&app)
        }
        "conflict" => {
            let first = app.load_config()?;
            let served = body(&first)?;
            let other = App::discover("app")?.php_ini("memory_limit", "96M");
            let refused = match body(&other) {
                Ok(body) => body,
                Err(error) if error.to_string().contains("\"memory_limit\"") => {
                    "refused".to_owned()
                }
                Err(error) => return Err(error),
            };
            Ok(format!("{served};{refused};{}", body(&first)?))
        }
        "linked" | "linked-phprc" => serve(app.load_config()?),
        "linked-unknown" => serve(app.php_ini("memory_limt", "1G")),
        // The request runs in the worker too, which executes the same `main`.
        "linked-after-send" | "linked-after-send-phprc" => {
            let app = app.load_config()?;
            body(&app)?;
            serve(app)
        }
        "linked-after-start" => {
            ripht::Engine::start()?;
            body(&app)?;
            serve(app)
        }
        "linked-after-run" | "extension-after-run" => {
            let request = ripht::execution::CliRequest::new().build("app/public/index.php")?;
            let _ = ripht::run(request)?;
            serve(match name {
                "linked-after-run" => app,
                _ => app.extensions(jobs),
            })
        }
        "held-streams-after-send" => {
            body(&app)?;
            let server = app
                .serve("127.0.0.1:0")
                .held_streams(HeldStreams::default());
            server.run()?;
            Ok("stopped".to_owned())
        }
        "linked-with-other-ini-after-send" => {
            let app = app.load_config()?;
            body(&app)?;
            serve(app.php_ini("memory_limit", "96M"))
        }
        "extension" => serve(app.load_config()?.extensions(jobs)),
        "plan-without-config" => {
            let runtime = ripht::app::RuntimeIdentity::new(
                ripht::execution::PHP_VERSION,
                format!("sha256:{}", "f".repeat(64)),
            )?;
            ripht::advanced::app::plan(
                app.php_ini("memory_limit", "96M"),
                ripht::EnvVars::builder().build()?,
                runtime,
            )?;
            Ok("planned".to_owned())
        }
        "bundled" | "bundled-phprc" | "bundled-unreadable" | "earlier-bundle" => {
            let runtime = Path::new("runtime");
            if !runtime.is_dir() {
                write_php_build(runtime, &std::env::current_exe()?)?;
            }
            let mut app = match name {
                "bundled-unreadable" => unreadable.load_config()?,
                _ => app.load_config()?,
            };
            if name == "earlier-bundle" {
                app = app.env_vars(
                    ripht::EnvVars::builder()
                        .values("test", [(EARLIER_WORKER_ENV, "1")])
                        .build()?,
                );
            }
            serve_with(app, Some(PhpBuild::open(runtime)?))
        }
        _ => Err(format!("unknown scenario {name}").into()),
    }
}

fn body(app: &App) -> Result<String, Box<dyn Error>> {
    Ok(String::from_utf8(app.get("/").send()?.body().to_vec())?)
}

/// The error of a request, which every later one gets too.
fn refused(app: &App) -> Result<String, Box<dyn Error>> {
    let first = body(app).expect_err("the first request is refused");
    let second = body(app).expect_err("so is the second");
    assert_eq!(second.to_string(), first.to_string());
    Err(first)
}

fn serve(app: App) -> Result<String, Box<dyn Error>> {
    serve_with(app, None)
}

fn serve_with(app: App, build: Option<PhpBuild>) -> Result<String, Box<dyn Error>> {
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
            let address: SocketAddr = server.local_address();
            let control = server.control();
            let response = request(address, "/").await;
            stop(server, control).await?;
            Ok(String::from_utf8(response_body(&response?)?)?)
        })
}

/// Registers the offload job `upper`, so the app's workers are extension workers.
struct Jobs;

impl Extension for Jobs {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(
            ExtensionName::new("jobs").expect("a valid extension name"),
            ExtensionVersion::new(1, 0, 0),
        )
        .declares(Capability::Offload)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        registry.offload()?.register("upper", |input: &[u8]| {
            Ok::<_, String>(input.to_ascii_uppercase())
        })
    }
}

fn jobs() -> Result<ripht::extension::RegisteredExtensions, ExtensionError> {
    ExtensionSet::new().add(Jobs).build()
}

fn chain(error: &dyn Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(&format!(" | {cause}"));
        source = cause.source();
    }
    text
}

fn write_app(project: &Path) -> std::io::Result<()> {
    for (app, entries) in [
        ("app", "memory_limit = \"64M\"\n"),
        (
            "unreadable",
            "error_log = '/logs/a~1'\nmemory_limit = \"64M\"\n",
        ),
    ] {
        let root = project.join(app);
        fs::create_dir_all(root.join("public"))?;
        fs::write(root.join("composer.json"), "{}")?;
        fs::write(
            root.join("public/index.php"),
            "<?php echo ini_get('memory_limit'), '|', ini_get('max_input_vars'), '|', ini_get('display_errors');",
        )?;
        fs::write(root.join("ripht.toml"), format!("[php.ini]\n{entries}"))?;
    }
    fs::write(
        project.join("php.ini"),
        "memory_limit=32M\nmax_input_vars=1234\ndisplay_errors=0\n",
    )
}
