//! Implementation of `ripht ext list` and `ripht ext check`.

use std::error::Error;
use std::io::Write;
use std::path::Path;

use ripht::config::ConfigOverrides;
use ripht::runtime::BuiltExtensions;
use serde::Serialize;

use super::{application_problem, composer_problem, load_configured_build, resolve_config};
use crate::locations::settings_problem;
use crate::problem::{CliProblemCode, CommandName, Problem, ProblemPhase};
use crate::{
    ExtArgs, ExtCommand, JsonAlreadyRendered, composer, emit_json_response, render_problem,
};

#[derive(Debug, Serialize)]
struct ExtensionListReport<'a> {
    extensions: &'a BuiltExtensions,
}

#[derive(Debug, Serialize)]
struct ComposerCheckReport<'a> {
    composer: &'a composer::ComposerReport,
}

pub(crate) fn run(args: ExtArgs, config_file: Option<&Path>) -> Result<(), Box<dyn Error>> {
    match args.command {
        ExtCommand::List(args) => {
            let report =
                |phase, problem| render_problem(args.json, CommandName::ExtList, phase, problem);
            let mut overrides = ConfigOverrides::default();
            overrides.build_store = args.build_store;
            let config =
                resolve_config(Path::new("."), config_file, overrides).map_err(|error| {
                    report(Some(ProblemPhase::Config), settings_problem(error.as_ref()))
                })?;
            let bundle = load_configured_build(&config, !args.json)
                .map_err(|error| report(None, error.with_code(CliProblemCode::BuildLoadFailed)))?;
            if args.json {
                emit_json_response(
                    CommandName::ExtList,
                    true,
                    Some(ExtensionListReport {
                        extensions: bundle.metadata().extensions(),
                    }),
                    None,
                )?;
            } else {
                crate::write_stdout(|stdout| {
                    for extension in bundle.metadata().extensions() {
                        let sources = extension
                            .sources()
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(", ");
                        let version = extension
                            .version()
                            .map_or_else(String::new, |version| format!(" {version}"));
                        writeln!(
                            stdout,
                            "{} ({sources}) {}{version}",
                            extension.name(),
                            extension.origin()
                        )?;
                    }
                    Ok(())
                })?;
            }
            Ok(())
        }
        ExtCommand::Check(args) => {
            let report =
                |phase, problem| render_problem(args.json, CommandName::ExtCheck, phase, problem);
            let app = args
                .app
                .canonicalize()
                .map_err(|error| report(None, application_problem(&args.app, &error)))?;
            let mut overrides = ConfigOverrides::default();
            overrides.build_store = args.build_store;
            let config = resolve_config(&app, config_file, overrides).map_err(|error| {
                report(Some(ProblemPhase::Config), settings_problem(error.as_ref()))
            })?;
            let bundle = load_configured_build(&config, !args.json)
                .map_err(|error| report(None, error.with_code(CliProblemCode::BuildLoadFailed)))?;
            let report = composer::check(&app, &bundle, args.composer.as_deref(), args.dev);
            render_composer_check(&report, &app, args.json)
        }
    }
}

fn render_composer_check(
    report: &composer::ComposerReport,
    app: &Path,
    json: bool,
) -> Result<(), Box<dyn Error>> {
    let healthy = report.is_satisfied();
    let problem = (!healthy).then(|| {
        composer_problem(report, app, true).with_code(CliProblemCode::ComposerUnsatisfied)
    });
    if json {
        emit_json_response(
            CommandName::ExtCheck,
            healthy,
            Some(ComposerCheckReport { composer: report }),
            problem.as_ref().map(Problem::json),
        )?;
        if !healthy {
            return Err(Box::new(JsonAlreadyRendered));
        }
    } else if let Some(problem) = problem {
        return Err(Box::new(problem));
    } else {
        crate::write_stdout(|stdout| {
            writeln!(stdout, "Composer requirements {}", report.summary())
        })?;
    }
    Ok(())
}
