//! Refuses a PHP prefix artifact that carries GNU libiconv instead of linking the system iconv.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::Args;
use serde_json::Value;

use crate::DynResult;

const GNU_ICONV_ARCHIVES: [&str; 2] = ["libiconv.a", "libcharset.a"];
const GNU_ICONV_FLAGS: [&str; 2] = ["-liconv", "-lcharset"];
/// GNU `iconv.h` renames `iconv_open`; the Mach-O spelling carries a leading underscore.
const GNU_ICONV_SYMBOLS: [&str; 2] = ["libiconv_open", "_libiconv_open"];
const SCANNED_ARCHIVES: [&str; 2] = ["libphp.a", "libxml2.a"];
const SYSTEM_ICONV_DIRECTIVE: &str = "rustc-link-lib=dylib=iconv";
const LINK_PLAN: &str = "php/lib/ripht-link-plan.json";

/// Refuse a PHP prefix artifact that carries GNU libiconv.
#[derive(Debug, Args)]
pub(crate) struct CheckPrefix {
    /// Artifact directory holding php/, licenses/ and stage.json.
    artifact: PathBuf,
}

pub(crate) fn run(args: CheckPrefix) -> DynResult<()> {
    let lib = args.artifact.join("php/lib");
    let tools = ToolOutput {
        symbols: stdout(
            Command::new("nm")
                .arg("-A")
                .args(SCANNED_ARCHIVES.map(|archive| lib.join(archive))),
        )?,
        libs: stdout(Command::new(args.artifact.join("php/bin/php-config")).arg("--libs"))?,
    };
    let problems = problems(&args.artifact, &tools)?;

    if problems.is_empty() {
        println!("{} links the system iconv", args.artifact.display());
        return Ok(());
    }
    for problem in &problems {
        eprintln!("{problem}");
    }
    Err(io::Error::other("RIPHT_PREFIX_GNU_ICONV").into())
}

/// What `nm -A` and `php-config --libs` report for the artifact's prefix.
struct ToolOutput {
    symbols: String,
    libs: String,
}

fn problems(artifact: &Path, tools: &ToolOutput) -> DynResult<Vec<String>> {
    let stage = read_json(artifact, "stage.json")?;
    let summary = read_json(artifact, "licenses/SUMMARY.json")?;
    let plan = read_json(artifact, LINK_PLAN)?;
    let mut problems = Vec::new();

    let locked = stage["build_lock"]["artifacts"]
        .as_array()
        .ok_or_else(|| io::Error::other("stage.json has no build_lock.artifacts list"))?;
    if locked.iter().any(|locked| locked["name"] == "libiconv") {
        problems.push("stage.json: the build lock names libiconv".to_string());
    }

    let licensed = summary["artifacts"]
        .as_object()
        .ok_or_else(|| io::Error::other("licenses/SUMMARY.json has no artifacts object"))?;
    for (name, entry) in licensed {
        let license = entry["license"].as_str().unwrap_or_default();
        if name != "php-src" && license.contains("LGPL") {
            problems.push(format!("licenses/SUMMARY.json: {name} is {license}"));
        }
    }

    for archive in GNU_ICONV_ARCHIVES {
        if artifact.join("php/lib").join(archive).exists() {
            problems.push(format!("php/lib/{archive} is part of GNU libiconv"));
        }
    }

    for line in tools.symbols.lines() {
        let symbol = line.split_whitespace().last().unwrap_or_default();
        if GNU_ICONV_SYMBOLS.contains(&symbol) {
            problems.push(format!("GNU libiconv symbol: {}", line.trim()));
        }
    }

    let directives = plan["directives"]
        .as_array()
        .ok_or_else(|| io::Error::other(format!("{LINK_PLAN} has no directives list")))?;
    let links_system_iconv = directives
        .iter()
        .any(|directive| directive == SYSTEM_ICONV_DIRECTIVE);
    match plan["target"]["os"].as_str() {
        Some("linux") => {
            for flag in GNU_ICONV_FLAGS {
                if tools.libs.split_whitespace().any(|token| token == flag) {
                    problems.push(format!(
                        "php-config --libs names {flag}; glibc has no such library"
                    ));
                }
            }
            if links_system_iconv {
                problems.push(format!(
                    "{LINK_PLAN}: the link plan links dylib=iconv; glibc has no libiconv"
                ));
            }
        }
        Some("macos") => {
            if !links_system_iconv {
                problems.push(format!(
                    "{LINK_PLAN}: the link plan does not link the system iconv ({SYSTEM_ICONV_DIRECTIVE})"
                ));
            }
        }
        other => {
            return Err(io::Error::other(format!(
                "{LINK_PLAN} names target os {other:?}; only linux and macos prefixes are checked"
            ))
            .into());
        }
    }

    Ok(problems)
}

fn read_json(artifact: &Path, relative: &str) -> DynResult<Value> {
    let path = artifact.join(relative);
    let bytes = fs::read(&path)
        .map_err(|error| io::Error::other(format!("cannot read {}: {error}", path.display())))?;
    serde_json::from_slice(&bytes).map_err(|error| {
        io::Error::other(format!("{} is not JSON: {error}", path.display())).into()
    })
}

fn stdout(command: &mut Command) -> DynResult<String> {
    let output = command.output().map_err(|error| {
        io::Error::other(format!("cannot run {:?}: {error}", command.get_program()))
    })?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "{:?} failed: {}",
            command.get_program(),
            String::from_utf8_lossy(&output.stderr)
        ))
        .into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    const MACOS_DIRECTIVES: [&str; 3] = [
        "rustc-link-search=native={prefix}/lib",
        "rustc-link-lib=dylib=xml2",
        "rustc-link-lib=dylib=iconv",
    ];
    const LINUX_DIRECTIVES: [&str; 2] = [
        "rustc-link-search=native={prefix}/lib",
        "rustc-link-arg={prefix}/lib/libripht_php_deps.a",
    ];

    struct Fixture {
        root: TempDir,
        tools: ToolOutput,
    }

    impl Fixture {
        fn macos() -> Self {
            Self::new("macos", &MACOS_DIRECTIVES, "-lxml2 -liconv -lm")
        }

        fn linux() -> Self {
            Self::new("linux", &LINUX_DIRECTIVES, "-lxml2 -lm -lpthread")
        }

        fn new(os: &str, directives: &[&str], libs: &str) -> Self {
            let root = tempfile::tempdir().unwrap();
            fs::create_dir_all(root.path().join("php/lib")).unwrap();
            fs::create_dir_all(root.path().join("licenses")).unwrap();
            let fixture = Self {
                root,
                tools: ToolOutput {
                    symbols: "php/lib/libphp.a:iconv.o: 0000000000000000 U _iconv_open\n"
                        .to_string(),
                    libs: libs.to_string(),
                },
            };
            fixture.write(
                "stage.json",
                &json!({"build_lock": {"artifacts": [{"name": "libxml2"}, {"name": "php-src"}]}}),
            );
            fixture.write(
                "licenses/SUMMARY.json",
                &json!({"artifacts": {"libxml2": {"license": "MIT"}, "php-src": {"license": "PHP-3.01"}}}),
            );
            fixture.write(
                "php/lib/ripht-link-plan.json",
                &json!({"target": {"os": os}, "directives": directives}),
            );
            fixture
        }

        fn write(&self, relative: &str, value: &serde_json::Value) {
            fs::write(self.root.path().join(relative), value.to_string()).unwrap();
        }

        fn problems(&self) -> Vec<String> {
            problems(self.root.path(), &self.tools).unwrap()
        }
    }

    fn assert_refused(fixture: &Fixture, expected: &str) {
        let problems = fixture.problems();
        assert!(
            problems.iter().any(|problem| problem.contains(expected)),
            "expected a problem naming {expected:?}, found {problems:?}"
        );
    }

    /// The lines after `opener` that start with `item`, unquoted.
    fn listed<'a>(text: &'a str, opener: &str, item: &str) -> Vec<&'a str> {
        text.lines()
            .skip_while(|line| *line != opener)
            .skip(1)
            .map_while(|line| line.strip_prefix(item))
            .map(|entry| entry.trim_matches('"'))
            .collect()
    }

    #[test]
    fn prefix_rebuild_paths_match_the_staleness_check() {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let workflow =
            fs::read_to_string(workspace.join(".github/workflows/php-prefix.yml")).unwrap();
        let script =
            fs::read_to_string(workspace.join(".github/scripts/prefix-artifact.sh")).unwrap();

        let rebuilt_on = listed(&workflow, "    paths:", "      - ");
        let checked = listed(&script, "staging_inputs=(", "  ");

        assert!(!rebuilt_on.is_empty(), "php-prefix.yml lists no push paths");
        assert_eq!(rebuilt_on, checked);
    }

    #[test]
    fn system_iconv_artifacts_pass() {
        assert_eq!(Fixture::macos().problems(), Vec::<String>::new());
        assert_eq!(Fixture::linux().problems(), Vec::<String>::new());
    }

    #[test]
    fn refuses_libiconv_in_the_build_lock() {
        let fixture = Fixture::linux();
        fixture.write(
            "stage.json",
            &json!({"build_lock": {"artifacts": [{"name": "libiconv"}]}}),
        );

        assert_refused(&fixture, "build lock names libiconv");
    }

    #[test]
    fn refuses_an_lgpl_library_but_not_php_src() {
        let fixture = Fixture::macos();
        fixture.write(
            "licenses/SUMMARY.json",
            &json!({"artifacts": {
                "libiconv": {"license": "LGPL-2.0-or-later"},
                "php-src": {"license": "PHP-3.01 AND LGPL-2.1-or-later"},
            }}),
        );

        let problems = fixture.problems();

        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].contains("libiconv is LGPL-2.0-or-later"),
            "{problems:?}"
        );
    }

    #[test]
    fn refuses_gnu_iconv_archives_in_the_prefix() {
        let fixture = Fixture::macos();
        fs::write(fixture.root.path().join("php/lib/libiconv.a"), b"!<arch>\n").unwrap();
        fs::write(
            fixture.root.path().join("php/lib/libcharset.a"),
            b"!<arch>\n",
        )
        .unwrap();

        assert_refused(&fixture, "php/lib/libiconv.a");
        assert_refused(&fixture, "php/lib/libcharset.a");
    }

    #[test]
    fn refuses_gnu_iconv_symbols_defined_or_undefined() {
        for line in [
            "php/lib/libphp.a:iconv.o: 0000000000001234 T _libiconv_open",
            "php/lib/libxml2.a:encoding.o:                  U libiconv_open",
        ] {
            let mut fixture = Fixture::linux();
            fixture.tools.symbols = format!("{line}\n");

            assert_refused(&fixture, line);
        }
    }

    #[test]
    fn ignores_symbols_that_only_contain_the_gnu_name() {
        let mut fixture = Fixture::linux();
        fixture.tools.symbols =
            "php/lib/libphp.a:x.o: 0000 T _xml_libiconv_open_wrapper\n".to_string();

        assert_eq!(fixture.problems(), Vec::<String>::new());
    }

    #[test]
    fn refuses_gnu_iconv_in_a_linux_link() {
        let mut fixture = Fixture::linux();
        fixture.tools.libs = "-lxml2 -liconv -lcharset -lm".to_string();
        fixture.write(
            "php/lib/ripht-link-plan.json",
            &json!({"target": {"os": "linux"}, "directives": ["rustc-link-lib=dylib=iconv"]}),
        );

        assert_refused(&fixture, "php-config --libs names -liconv");
        assert_refused(&fixture, "php-config --libs names -lcharset");
        assert_refused(&fixture, "the link plan links dylib=iconv");
    }

    #[test]
    fn refuses_a_macos_link_plan_without_the_system_iconv() {
        let fixture = Fixture::macos();
        fixture.write(
            "php/lib/ripht-link-plan.json",
            &json!({"target": {"os": "macos"}, "directives": LINUX_DIRECTIVES}),
        );

        assert_refused(&fixture, "does not link the system iconv");
    }

    #[test]
    fn refuses_an_artifact_for_an_unknown_target() {
        let fixture = Fixture::macos();
        fixture.write(
            "php/lib/ripht-link-plan.json",
            &json!({"target": {"os": "windows"}, "directives": []}),
        );

        assert!(problems(fixture.root.path(), &fixture.tools).is_err());
    }
}
