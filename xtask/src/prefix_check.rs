//! Refuses a PHP prefix artifact that carries GNU libiconv instead of linking the system iconv,
//! whose macOS `libphp.a` requires a newer macOS than `MACOSX_DEPLOYMENT_TARGET`, that lacks
//! compiled JIT, or whose link plan is not this Ripht's schema.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::Args;
use ripht_runtime_manifest::LINK_PLAN_SCHEMA_VERSION;
use serde_json::Value;

use crate::DynResult;

const GNU_ICONV_ARCHIVES: [&str; 2] = ["libiconv.a", "libcharset.a"];
const GNU_ICONV_FLAGS: [&str; 2] = ["-liconv", "-lcharset"];
/// GNU `iconv.h` renames `iconv_open`; the Mach-O spelling carries a leading underscore.
const GNU_ICONV_SYMBOLS: [&str; 2] = ["libiconv_open", "_libiconv_open"];
const SCANNED_ARCHIVES: [&str; 2] = ["libphp.a", "libxml2.a"];
const SYSTEM_ICONV_DIRECTIVE: &str = "rustc-link-lib=dylib=iconv";
const LINK_PLAN: &str = "php/lib/ripht-link-plan.json";
const PHP_CONFIG_HEADER: &str = "php/include/php/main/php_config.h";
/// How `nm -A` names a symbol of the JIT object archived into `libphp.a`.
const JIT_OBJECT_SYMBOL: &str = "libphp.a:zend_jit.o:";

/// Refuse a PHP prefix holding GNU libiconv, code for a newer macOS than its target, no compiled
/// JIT, or a link plan of another schema.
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
        load_commands: if cfg!(target_os = "macos") {
            Some(stdout(
                Command::new("otool").arg("-l").arg(lib.join("libphp.a")),
            )?)
        } else {
            None
        },
        deployment_target: env::var("MACOSX_DEPLOYMENT_TARGET").ok(),
    };
    let problems = problems(&args.artifact, &tools)?;

    if problems.is_empty() {
        println!(
            "{} links the system iconv, meets the macOS deployment target, has compiled JIT and a \
             current link plan",
            args.artifact.display()
        );
        return Ok(());
    }
    for problem in &problems {
        eprintln!("{problem}");
    }
    Err(io::Error::other("RIPHT_PREFIX_REFUSED").into())
}

/// What `nm -A`, `php-config --libs` and, on macOS, `otool -l` report for the
/// artifact's prefix, and the deployment target it must meet.
struct ToolOutput {
    symbols: String,
    libs: String,
    load_commands: Option<String>,
    deployment_target: Option<String>,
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

    let config = fs::read_to_string(artifact.join(PHP_CONFIG_HEADER))
        .map_err(|error| io::Error::other(format!("{PHP_CONFIG_HEADER}: {error}")))?;
    if !config
        .lines()
        .any(|line| line.split_whitespace().eq(["#define", "HAVE_JIT", "1"]))
    {
        problems.push(format!(
            "{PHP_CONFIG_HEADER} does not declare #define HAVE_JIT 1; Ripht's PHP builds ship \
             compiled JIT"
        ));
    }
    if !tools
        .symbols
        .lines()
        .any(|line| line.contains(JIT_OBJECT_SYMBOL))
    {
        problems.push("php/lib/libphp.a has no zend_jit.o member".to_string());
    }
    if plan["schema_version"] != LINK_PLAN_SCHEMA_VERSION {
        problems.push(format!(
            "{LINK_PLAN}: link plan schema {} is not this Ripht's schema {LINK_PLAN_SCHEMA_VERSION}",
            plan["schema_version"]
        ));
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
            if let Some(load_commands) = &tools.load_commands {
                match &tools.deployment_target {
                    Some(target) => problems.extend(newer_members(load_commands, target)),
                    None => problems.push(
                        "MACOSX_DEPLOYMENT_TARGET is unset; cargo sets it from .cargo/config.toml"
                            .to_string(),
                    ),
                }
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

/// One problem per minimum macOS version above `target` that a `libphp.a`
/// member requires, from `otool -l`: `LC_BUILD_VERSION` `minos`, or
/// `LC_VERSION_MIN_MACOSX` `version`.
fn newer_members(load_commands: &str, target: &str) -> Vec<String> {
    let Some(target_version) = macos_version(target) else {
        return vec![format!(
            "MACOSX_DEPLOYMENT_TARGET {target} is not a macOS version"
        )];
    };
    // Each newer version: how many members require it, and the first one.
    let mut newer = BTreeMap::<(Option<Vec<u32>>, &str), (usize, &str)>::new();
    let (mut member, mut command) = ("", "");
    for line in load_commands.lines() {
        if let Some((_, name)) = line
            .strip_suffix("):")
            .and_then(|line| line.rsplit_once('('))
        {
            member = name;
            continue;
        }
        let required = match line.split_whitespace().collect::<Vec<_>>()[..] {
            ["cmd", name] => {
                command = name;
                continue;
            }
            ["minos", version] => version,
            ["version", version] if command == "LC_VERSION_MIN_MACOSX" => version,
            _ => continue,
        };
        let version = macos_version(required);
        if version
            .as_ref()
            .is_none_or(|version| *version > target_version)
        {
            newer.entry((version, required)).or_insert((0, member)).0 += 1;
        }
    }
    newer
        .into_iter()
        .map(|((_, required), (count, first))| {
            let members = if count == 1 { "member requires" } else { "members require" };
            format!(
                "libphp.a: {count} {members} macOS {required} ({first}); MACOSX_DEPLOYMENT_TARGET is {target}"
            )
        })
        .collect()
}

/// `major.minor.patch` with missing components as zero, so `12` equals `12.0`.
fn macos_version(text: &str) -> Option<Vec<u32>> {
    let mut components = text
        .split('.')
        .map(|component| component.parse().ok())
        .collect::<Option<Vec<u32>>>()?;
    if components.len() > 3 {
        return None;
    }
    components.resize(3, 0);
    Some(components)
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

    #[cfg(unix)]
    #[test]
    fn a_tool_s_output_is_returned_only_when_it_succeeds() {
        assert_eq!(
            stdout(Command::new("sh").args(["-c", "printf ok"])).unwrap(),
            "ok"
        );

        let refused = stdout(Command::new("sh").args(["-c", "printf out; echo why >&2; exit 3"]))
            .unwrap_err()
            .to_string();
        assert!(refused.contains("failed: why"), "{refused}");
    }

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
            fs::create_dir_all(root.path().join("php/include/php/main")).unwrap();
            fs::create_dir_all(root.path().join("licenses")).unwrap();
            fs::write(
                root.path().join(PHP_CONFIG_HEADER),
                "#define HAVE_OPCACHE 1\n#define HAVE_JIT 1\n",
            )
            .unwrap();
            let fixture = Self {
                root,
                tools: ToolOutput {
                    symbols: "php/lib/libphp.a:iconv.o: 0000000000000000 U _iconv_open\n\
                              php/lib/libphp.a:zend_jit.o: 0000000000000000 T _zend_jit_startup\n"
                        .to_string(),
                    libs: libs.to_string(),
                    load_commands: (os == "macos")
                        .then(|| member("main.o", "LC_BUILD_VERSION", "minos", "12.0")),
                    deployment_target: (os == "macos").then(|| "12.0".to_string()),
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
                &json!({
                    "schema_version": LINK_PLAN_SCHEMA_VERSION,
                    "target": {"os": os},
                    "directives": directives,
                }),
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

    /// One `libphp.a` member as `otool -l` prints it.
    fn member(name: &str, command: &str, field: &str, version: &str) -> String {
        format!(
            "/prefix/lib/libphp.a({name}):\nLoad command 0\n      cmd LC_SEGMENT_64\n  cmdsize 1672\n\
             Load command 1\n      cmd {command}\n  cmdsize 24\n platform 1\n    {field} {version}\n\
                   sdk 26.5\n   ntools 0\n"
        )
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
    fn refuses_a_prefix_whose_header_does_not_declare_compiled_jit() {
        let fixture = Fixture::linux();
        fs::write(
            fixture.root.path().join(PHP_CONFIG_HEADER),
            "#define HAVE_OPCACHE 1\n/* #undef HAVE_JIT */\n",
        )
        .unwrap();

        assert_refused(&fixture, "HAVE_JIT");
    }

    #[test]
    fn refuses_a_libphp_without_the_jit_object() {
        let mut fixture = Fixture::macos();
        fixture.tools.symbols =
            "php/lib/libphp.a:iconv.o: 0000000000000000 U _iconv_open\n".to_string();

        assert_refused(&fixture, "zend_jit.o");
    }

    #[test]
    fn refuses_a_link_plan_of_another_schema() {
        let fixture = Fixture::linux();
        fixture.write(
            "php/lib/ripht-link-plan.json",
            &json!({"schema_version": 5, "target": {"os": "linux"}, "directives": LINUX_DIRECTIVES}),
        );

        assert_refused(&fixture, "schema 5");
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
        fixture
            .tools
            .symbols
            .push_str("php/lib/libphp.a:x.o: 0000 T _xml_libiconv_open_wrapper\n");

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

    #[test]
    fn refuses_libphp_members_built_for_a_newer_macos() {
        let mut fixture = Fixture::macos();
        fixture.tools.load_commands = Some(
            [
                member("main.o", "LC_BUILD_VERSION", "minos", "12.0"),
                member("zend.o", "LC_BUILD_VERSION", "minos", "14.0"),
                member("zend_jit.o", "LC_BUILD_VERSION", "minos", "14.0"),
                member("old.o", "LC_VERSION_MIN_MACOSX", "version", "12.1"),
            ]
            .concat(),
        );

        let problems = fixture.problems();

        assert_eq!(
            problems,
            [
                "libphp.a: 1 member requires macOS 12.1 (old.o); MACOSX_DEPLOYMENT_TARGET is 12.0",
                "libphp.a: 2 members require macOS 14.0 (zend.o); MACOSX_DEPLOYMENT_TARGET is 12.0",
            ]
        );
    }

    #[test]
    fn compares_macos_versions_by_component() {
        for (minos, target, newer) in [
            ("12", "12.0", false),
            ("12.0.0", "12", false),
            ("12.0.1", "12.0", true),
            ("9.0", "12.0", false),
            ("12.10", "12.9", true),
            ("13.0", "12.10", true),
        ] {
            let mut fixture = Fixture::macos();
            fixture.tools.load_commands =
                Some(member("main.o", "LC_BUILD_VERSION", "minos", minos));
            fixture.tools.deployment_target = Some(target.to_string());

            assert_eq!(
                !fixture.problems().is_empty(),
                newer,
                "{minos} against {target}"
            );
        }
    }

    #[test]
    fn ignores_version_fields_of_other_load_commands() {
        let mut fixture = Fixture::macos();
        fixture.tools.load_commands =
            Some(member("main.o", "LC_SOURCE_VERSION", "version", "99.0"));

        assert_eq!(fixture.problems(), Vec::<String>::new());
    }

    #[test]
    fn refuses_an_unreadable_macos_version() {
        let mut fixture = Fixture::macos();
        fixture.tools.load_commands = Some(member("main.o", "LC_BUILD_VERSION", "minos", "n/a"));

        assert_refused(&fixture, "macOS n/a");

        fixture.tools.load_commands = Some(member("main.o", "LC_BUILD_VERSION", "minos", "12.0"));
        fixture.tools.deployment_target = Some("twelve".to_string());

        assert_refused(
            &fixture,
            "MACOSX_DEPLOYMENT_TARGET twelve is not a macOS version",
        );
    }

    #[test]
    fn refuses_a_macos_artifact_without_a_deployment_target() {
        let mut fixture = Fixture::macos();
        fixture.tools.deployment_target = None;

        assert_refused(&fixture, "MACOSX_DEPLOYMENT_TARGET is unset");
    }
}
