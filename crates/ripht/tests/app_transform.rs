//! `App::transform`, in-process.
//!
//! PHP starts once per process, so each scenario runs in a child of this
//! binary.

use std::error::Error;
use std::path::Path;
use std::process::Command;

use ripht::execution::TraceError;
use ripht::{App, Edit, Rejection, SourceFile, Transform};

const SCENARIO: &str = "--transform-scenario";

/// Writes `greeting` over the word `ORIGINAL`, and refuses `eval`.
struct Greet {
    greeting: &'static str,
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
            .map(|(start, word)| Edit::replace(start..start + word.len(), self.greeting))
            .collect())
    }
}

const HELLO: Greet = Greet {
    greeting: "hello",
    version: 1,
};
const GOODBYE: Greet = Greet {
    greeting: "goodbye",
    version: 2,
};

fn main() -> Result<(), Box<dyn Error>> {
    let args = std::env::args().collect::<Vec<_>>();
    if args.get(1).is_some_and(|arg| arg == SCENARIO) {
        println!("{}", scenario(&args[2])?);
        return Ok(());
    }

    let project = tempfile::tempdir()?;
    write_app(project.path())?;

    let mut scenarios = vec![
        ("send", "hello from line 2, hello vendor"),
        (
            "output",
            "caught greet: eval() is not allowed at Report.php:3",
        ),
        ("refused-later", REFUSED_LATER),
        ("added-later", ADDED_LATER),
        ("php-already-started", ALREADY_STARTED),
    ];
    if cfg!(feature = "native-functions") {
        scenarios.push(("beside-functions-and-tracing", "hello Ana, traced"));
    }
    for (name, expected) in scenarios {
        assert_eq!(run(project.path(), name)?, expected, "scenario {name}");
    }

    Ok(())
}

const REFUSED_LATER: &str = "hello from line 2, hello vendor; PHP in this process compiles files \
     with the transform greet@1, and this app has the transform greet@2; run apps with different \
     transforms in separate processes; hello from line 2, hello vendor";
const ADDED_LATER: &str = "ORIGINAL from line 2, ORIGINAL vendor; PHP in this process compiles \
     files with no transforms, and this app has the transform greet@1; run apps with different \
     transforms in separate processes";

const ALREADY_STARTED: &str = "PHP started before this app's transforms could apply; send the \
     app's first request, or serve it, before anything else in the process configures or starts PHP";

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
    let app = App::discover("app")?;
    match name {
        "send" => body(&app.transform(HELLO)),
        "output" => Ok(app
            .transform(HELLO)
            .command(["report"])
            .output()?
            .text()
            .trim_end()
            .to_owned()),
        "refused-later" => {
            let first = app.clone().transform(HELLO);
            let (served, refused) = (body(&first)?, refusal(&app.transform(GOODBYE))?);
            Ok(format!("{served}; {refused}; {}", body(&first)?))
        }
        "added-later" => Ok(format!(
            "{}; {}",
            body(&app)?,
            refusal(&app.clone().transform(HELLO))?
        )),
        "php-already-started" => {
            ripht::Engine::start()?;
            let trace = ripht::execution::TracePatterns::new().include("strlen");
            let traced = app.clone().trace(trace);

            assert!(matches!(
                traced.get("/").send(),
                Err(ripht::Error::Trace(TraceError::NotRegistered))
            ));
            let refused = refusal(&app.transform(HELLO))?;
            assert_eq!(refusal(&traced.transform(HELLO))?, refused);
            Ok(refused)
        }
        #[cfg(feature = "native-functions")]
        "beside-functions-and-tracing" => {
            let app = app
                .function(ripht::PhpFunction::new("visitor", [], || "Ana".to_owned())?)?
                .trace(ripht::execution::TracePatterns::new().include("strtolower"))
                .transform(HELLO);
            let result = app.get("/?visitor").send()?;
            let traced = result
                .trace()
                .is_some_and(|trace| !trace.nodes().is_empty());
            Ok(format!(
                "{}, {}",
                result.text(),
                if traced { "traced" } else { "not traced" }
            ))
        }
        _ => Err(format!("unknown scenario {name}").into()),
    }
}

fn body(app: &App) -> Result<String, Box<dyn Error>> {
    Ok(app.get("/").send()?.text())
}

fn refusal(app: &App) -> Result<String, Box<dyn Error>> {
    match app.get("/").send() {
        Ok(result) => Err(format!("PHP served the app: {}", result.text()).into()),
        Err(error) => {
            assert_eq!(error.code(), "transform.failed");
            Ok(error.to_string())
        }
    }
}

fn write_app(project: &Path) -> Result<(), Box<dyn Error>> {
    let app = project.join("app");
    for directory in ["public", "bin", "src", "vendor/acme"] {
        std::fs::create_dir_all(app.join(directory))?;
    }
    for (name, source) in [
        ("composer.json", "{}"),
        (
            "public/index.php",
            "<?php\n$greeting = 'ORIGINAL from line ' . __LINE__;\n\
             if (isset($_GET['visitor'])) {\n    exit('ORIGINAL ' . ucfirst(strtolower(visitor())));\n}\n\
             echo $greeting, ', ', require __DIR__ . '/../vendor/acme/greeting.php';\n",
        ),
        (
            "vendor/acme/greeting.php",
            "<?php\nreturn 'ORIGINAL vendor';\n",
        ),
        (
            "bin/console",
            "<?php\ntry {\n    require __DIR__ . '/../src/Report.php';\n} catch (CompileError $error) {\n    \
             echo 'caught ', $error->getMessage(), ' at ', basename($error->getFile()), ':', $error->getLine();\n}\n",
        ),
        ("src/Report.php", "<?php\n\neval('return 1;');\n"),
    ] {
        std::fs::write(app.join(name), source)?;
    }
    Ok(())
}
