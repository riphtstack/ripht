#![cfg(feature = "run")]

use std::ffi::OsString;

use ripht::Command;
use ripht::command::{
    CommandAction, CommandExecutionError, CommandParseError, CommandStartup, IniSelection,
    LineAction, OptionError, OptionErrorKind, PreparedCommand, ReflectionTarget,
};

fn parse(args: &[&str]) -> Command {
    let args = args.iter().map(OsString::from).collect::<Vec<_>>();

    Command::parse(&args).expect("supported PHP command")
}

fn parse_ripht_run(args: &[&str]) -> Result<Command, CommandParseError> {
    let args = args.iter().map(OsString::from).collect::<Vec<_>>();

    Command::parse_ripht_run(&args)
}

#[test]
fn trace_options_are_opt_in_and_keep_php_startup_order() {
    assert!(matches!(
        Command::parse(&["--trace=App\\*".into(), "script.php".into()]),
        Err(CommandParseError::Option(_))
    ));

    let command = parse_ripht_run(&[
        "-n",
        "--trace=App\\*",
        "-d",
        "display_errors=1",
        "--trace",
        "helper",
        "--trace-exclude=App\\Hidden::*",
        "-cproject.ini",
        "script.php",
        "--trace=script-argument",
    ])
    .expect("trace command");

    assert_eq!(
        command.startup.ini,
        IniSelection::Path("project.ini".into())
    );
    assert_eq!(
        command.startup.directives,
        vec![OsString::from("display_errors=1")]
    );
    let trace = command.startup.trace.expect("trace selection");
    let patterns = trace.into_patterns();
    assert_eq!(patterns.includes(), ["App\\*", "helper"]);
    assert_eq!(patterns.excludes(), ["App\\Hidden::*"]);
    assert_eq!(
        command.action,
        CommandAction::Script {
            path: "script.php".into(),
            arguments: vec!["--trace=script-argument".into()],
        }
    );
}

#[test]
fn trace_selection_rejects_exclude_only_and_inspection() {
    assert_eq!(
        parse_ripht_run(&["--trace-exclude=helper", "script.php"]),
        Err(CommandParseError::TraceRequiresInclude)
    );

    for action in ["-i", "-m", "-l", "--version", "--rf=strlen"] {
        assert_eq!(
            parse_ripht_run(&["--trace=strlen", action]),
            Err(CommandParseError::UnsupportedTraceAction),
            "{action}"
        );
    }

    assert_eq!(
        parse_ripht_run(&["--trace=", "script.php"]),
        Err(CommandParseError::MissingOperand { option: "--trace" })
    );

    for next in ["--trace-exclude=helper", "--", "-n"] {
        assert_eq!(
            parse_ripht_run(&["--trace", next, "script.php"]),
            Err(CommandParseError::MissingOperand { option: "--trace" }),
            "{next}"
        );
    }

    assert_eq!(
        parse_ripht_run(&["--trace-exclude", "--trace=helper", "script.php"]),
        Err(CommandParseError::MissingOperand {
            option: "--trace-exclude"
        })
    );
}

#[test]
fn trace_options_after_explicit_php_action_are_program_arguments() {
    for action in [&["-f", "script.php"][..], &["-r", "echo 1;"][..]] {
        let args = action
            .iter()
            .copied()
            .chain(["--trace=argument", "--trace-exclude=argument"])
            .collect::<Vec<_>>();
        let command = parse_ripht_run(&args).expect("PHP arguments");

        assert_eq!(command.startup.trace, None);
        match command.action {
            CommandAction::Script { arguments, .. } | CommandAction::Inline { arguments, .. } => {
                assert_eq!(
                    arguments,
                    vec![
                        OsString::from("--trace=argument"),
                        OsString::from("--trace-exclude=argument")
                    ]
                )
            }
            other => panic!("expected executable action, got {other:?}"),
        }
    }

    let stdin = parse_ripht_run(&["--", "--trace=argument"]).expect("stdin argument");
    assert_eq!(stdin.startup.trace, None);
    assert_eq!(
        stdin.action,
        CommandAction::Stdin {
            arguments: vec!["--trace=argument".into()]
        }
    );
}

#[cfg(unix)]
#[test]
fn trace_pattern_requires_utf8_but_php_argv_does_not() {
    use std::os::unix::ffi::OsStringExt;

    let invalid = OsString::from_vec(vec![b'X', 0xff]);
    assert_eq!(
        Command::parse_ripht_run(&["--trace".into(), invalid.clone(), "script.php".into()]),
        Err(CommandParseError::NonUtf8TracePattern)
    );

    let command = Command::parse_ripht_run(&[
        "--trace=strlen".into(),
        "script.php".into(),
        invalid.clone(),
    ])
    .expect("byte-preserving PHP argument");
    assert_eq!(
        command.action,
        CommandAction::Script {
            path: "script.php".into(),
            arguments: vec![invalid],
        }
    );
}

#[test]
fn bare_script_ends_option_parsing() {
    let command = parse(&["script.php", "--", "-d", "display_errors=1"]);

    assert_eq!(
        command.action,
        CommandAction::Script {
            path: "script.php".into(),
            arguments: vec!["--".into(), "-d".into(), "display_errors=1".into()],
        }
    );
    assert_eq!(command.startup, CommandStartup::default());
}

#[test]
fn explicit_file_and_inline_source_continue_option_parsing_until_a_program_operand() {
    let file = parse(&[
        "-f",
        "script.php",
        "-d",
        "display_errors=1",
        "alpha",
        "--",
        "beta",
    ]);

    assert_eq!(
        file.action,
        CommandAction::Script {
            path: "script.php".into(),
            arguments: vec!["alpha".into(), "--".into(), "beta".into()],
        }
    );
    assert_eq!(
        file.startup.directives,
        vec![OsString::from("display_errors=1")]
    );

    let inline = parse(&["-r", "echo 1;", "-dfoo=bar", "--", "-v"]);

    assert_eq!(
        inline.action,
        CommandAction::Inline {
            code: "echo 1;".into(),
            arguments: vec!["-v".into()],
        }
    );
    assert_eq!(inline.startup.directives, vec![OsString::from("foo=bar")]);
}

#[test]
fn stdin_and_separator_keep_program_arguments() {
    assert_eq!(
        parse(&[]).action,
        CommandAction::Stdin {
            arguments: Vec::new(),
        }
    );
    assert_eq!(
        parse(&["--", "-n", "--"]).action,
        CommandAction::Stdin {
            arguments: vec!["-n".into(), "--".into()],
        }
    );
    assert_eq!(
        parse(&["-"]).action,
        CommandAction::Script {
            path: "-".into(),
            arguments: Vec::new(),
        }
    );
}

#[test]
fn lint_accepts_stdin_bare_scripts_and_explicit_file() {
    let paths = |paths: &[&str]| CommandAction::Lint {
        paths: paths.iter().map(OsString::from).collect(),
    };
    assert_eq!(parse(&["-l"]).action, paths(&[]));
    assert_eq!(parse(&["-l", "script.php"]).action, paths(&["script.php"]));
    assert_eq!(
        parse(&["-f", "script.php", "-l"]).action,
        paths(&["script.php"])
    );
    assert_eq!(
        parse(&["-l", "-fscript.php"]).action,
        paths(&["script.php"])
    );
    // php lints each argument after the first script, up to a `--`.
    assert_eq!(
        parse(&["-l", "a.php", "b.php", "--", "c.php"]).action,
        paths(&["a.php", "b.php"])
    );
    assert_eq!(
        parse(&["-f", "a.php", "-l", "b.php"]).action,
        paths(&["a.php", "b.php"])
    );
}

#[test]
fn scripts_an_action_does_not_run_are_still_checked() {
    assert_eq!(
        parse(&["-f", "a.php", "-r", "echo 1;"]).checked_script,
        Some("a.php".into())
    );
    assert_eq!(
        parse(&["--ini", "diff"]).checked_script,
        Some("diff".into())
    );
    assert_eq!(
        parse(&["--rf", "strlen", "x.php"]).checked_script,
        Some("x.php".into())
    );
    assert_eq!(parse(&["-r", "echo 1;", "a.php"]).checked_script, None);
}

#[test]
fn an_unsupported_option_yields_to_a_later_inspection() {
    assert_eq!(
        parse(&["--repeat", "2", "-v"]).action,
        CommandAction::Version
    );
    assert_eq!(parse(&["--repeat", "2", "-h"]).action, CommandAction::Help);
    assert!(matches!(
        Command::parse(&["--repeat".into(), "2".into(), "-x".into()]),
        Err(CommandParseError::Option(_))
    ));
    assert!(matches!(
        Command::parse(&["--repeat".into(), "2".into(), "-r".into(), "echo 1;".into()]),
        Err(CommandParseError::UnsupportedOption { .. })
    ));
}

#[test]
fn trace_options_after_a_non_running_action_are_refused() {
    for action in [&["-l"][..], &["--ini"], &["--rf", "strlen"]] {
        let args = action
            .iter()
            .copied()
            .chain(["--trace", "x"])
            .collect::<Vec<_>>();
        assert_eq!(
            parse_ripht_run(&args),
            Err(CommandParseError::UnsupportedTraceAction),
            "{args:?}"
        );
    }
}

#[test]
fn diagnostics_and_reflection_are_typed() {
    assert_eq!(parse(&["-i"]).action, CommandAction::Info);
    assert_eq!(parse(&["-m"]).action, CommandAction::Modules);
    assert_eq!(parse(&["--ini"]).action, CommandAction::Ini { diff: false });
    // php-cli 8.4's `--ini` takes no operand.
    assert_eq!(
        parse(&["--ini=diff"]).action,
        CommandAction::Ini {
            diff: ripht_php_sapi::PHP_VERSION_ID >= 80500
        }
    );
    assert_eq!(parse(&["-h"]).action, CommandAction::Help);
    assert_eq!(parse(&["--version"]).action, CommandAction::Version);
    assert_eq!(
        parse(&["--ri=opcache"]).action,
        CommandAction::Reflection {
            target: ReflectionTarget::ExtensionInfo,
            name: "opcache".into(),
        }
    );
    assert_eq!(
        parse(&["--re", "opcache"]).action,
        CommandAction::Reflection {
            target: ReflectionTarget::Extension,
            name: "opcache".into(),
        }
    );
}

#[test]
fn attached_empty_reflection_operands_name_no_option() {
    for (option, target) in [
        ("--rf", ReflectionTarget::Function),
        ("--rc", ReflectionTarget::Class),
        ("--re", ReflectionTarget::Extension),
        ("--ri", ReflectionTarget::ExtensionInfo),
        ("--rz", ReflectionTarget::ZendExtension),
    ] {
        // php's long-name scan never splits at a final `=`, so `--rf=` names
        // no option, and php reports its own `-` as missing.
        assert_eq!(
            Command::parse(&[format!("{option}=").into()]),
            Err(option_error(1, 1, OptionErrorKind::MissingOperand(b'-'))),
            "{option}"
        );
        assert_eq!(
            parse(&[option, ""]).action,
            CommandAction::Reflection {
                target,
                name: "".into(),
            }
        );
    }
}

#[test]
fn command_preparation_keeps_native_modes_and_unsupported_actions_typed() {
    assert!(matches!(
        CommandAction::Info.prepare(),
        Ok(PreparedCommand::Native(_))
    ));
    assert!(matches!(
        CommandAction::Ini { diff: false }.prepare(),
        Ok(PreparedCommand::Native(_))
    ));
    assert!(matches!(
        CommandAction::Help.prepare(),
        Err(CommandExecutionError::UnsupportedAction)
    ));
    assert!(matches!(
        CommandAction::Script {
            path: "missing-script.php".into(),
            arguments: Vec::new(),
        }
        .prepare(),
        Err(CommandExecutionError::Request(_))
    ));
}

#[test]
fn first_inspection_option_precedes_program_execution() {
    assert_eq!(parse(&["-i", "-r", "echo 1;"]).action, CommandAction::Info);
    assert_eq!(parse(&["-r", "echo 1;", "-i"]).action, CommandAction::Info);
    assert_eq!(parse(&["-m", "-v"]).action, CommandAction::Modules);
    assert_eq!(parse(&["-v", "-m"]).action, CommandAction::Version);
    // php acts on the first of -h, -?, -i, -v and -m.
    assert_eq!(parse(&["-h", "-i"]).action, CommandAction::Help);
    assert_eq!(parse(&["--help", "-m"]).action, CommandAction::Help);
    assert_eq!(parse(&["-v", "-h"]).action, CommandAction::Version);
    assert_eq!(parse(&["-h", "-x"]).action, CommandAction::Help);
    assert_eq!(parse(&["-i", "-h"]).action, CommandAction::Info);
}

#[test]
fn ini_path_wins_over_ignore_regardless_of_option_order() {
    for args in [
        &["-n", "-c", "project.ini", "-r", "echo 1;"][..],
        &["-cproject.ini", "-n", "-r", "echo 1;"][..],
    ] {
        assert_eq!(
            parse(args).startup.ini,
            IniSelection::Path("project.ini".into())
        );
    }

    assert_eq!(parse(&["-nr", "echo 1;"]).startup.ini, IniSelection::Ignore);
    assert_eq!(
        parse(&["-d", "display_errors", "-dfoo=bar"])
            .startup
            .directives,
        vec![OsString::from("display_errors"), OsString::from("foo=bar")]
    );
}

#[test]
fn operands_can_look_like_options_and_subcommand_names_are_not_special() {
    assert_eq!(
        parse(&["-r", "-v"]).action,
        CommandAction::Inline {
            code: "-v".into(),
            arguments: Vec::new(),
        }
    );
    assert_eq!(
        parse(&["-f", "--"]).action,
        CommandAction::Script {
            path: "--".into(),
            arguments: Vec::new(),
        }
    );
    assert_eq!(
        parse(&["doctor"]).action,
        CommandAction::Script {
            path: "doctor".into(),
            arguments: Vec::new(),
        }
    );
    assert_eq!(
        parse(&["-r", ""]).action,
        CommandAction::Inline {
            code: "".into(),
            arguments: Vec::new(),
        }
    );
}

fn option_error(argument: usize, column: usize, kind: OptionErrorKind) -> CommandParseError {
    CommandParseError::Option(OptionError {
        argument,
        column,
        kind,
    })
}

#[test]
fn errors_name_what_php_names_at_the_position_php_names() {
    assert_eq!(
        Command::parse(&["-d".into()]),
        Err(option_error(1, 2, OptionErrorKind::MissingOperand(b'd')))
    );
    assert_eq!(
        Command::parse(&["-n".into(), "-x".into()]),
        Err(option_error(2, 2, OptionErrorKind::NotFound(b'x')))
    );
    assert_eq!(
        Command::parse(&["-nx".into()]),
        Err(option_error(1, 3, OptionErrorKind::NotFound(b'x')))
    );
    // An unknown long option reads as php reads it: its own `-`, missing.
    assert_eq!(
        Command::parse(&["--foo".into()]),
        Err(option_error(1, 1, OptionErrorKind::MissingOperand(b'-')))
    );
    // `-z` loads a Zend extension in php-cli 8.4 and is unknown from 8.5.
    let zend_extension = Command::parse(&["-z".into(), "x.so".into()]);
    if ripht_php_sapi::PHP_VERSION_ID < 80500 {
        assert_eq!(
            zend_extension,
            Err(CommandParseError::UnsupportedOption {
                option: "-z".into(),
            })
        );
    } else {
        assert_eq!(
            zend_extension,
            Err(option_error(1, 2, OptionErrorKind::NotFound(b'z')))
        );
    }
}

#[test]
fn a_server_option_reads_the_rest_as_php_s_development_server_does() {
    let command = parse(&[
        "-C",
        "-S",
        "localhost:8000",
        "-t",
        "public",
        "-d",
        "precision=3",
        "-q",
        "-e",
        "router.php",
        "ignored",
    ]);
    assert_eq!(
        command.action,
        CommandAction::Serve {
            address: "localhost:8000".into(),
            document_root: Some("public".into()),
            router_script: Some("router.php".into()),
            quiet: true,
        }
    );
    assert_eq!(command.startup.directives, ["precision=3"]);
    assert!(command.startup.extended_info);
    let command = parse(&["-S", "x:1", "-c", "dev.ini", "-n"]);
    assert_eq!(command.startup.ini, IniSelection::Path("dev.ini".into()));
    assert_eq!(
        parse(&["-n", "-S", "x:1"]).startup.ini,
        IniSelection::Ignore
    );
    assert!(matches!(
        parse(&["-S", "x:1"]).action,
        CommandAction::Serve {
            document_root: None,
            router_script: None,
            ..
        }
    ));
}

#[test]
fn an_option_that_returns_at_once_starts_no_server() {
    for (option, action) in [
        ("-h", CommandAction::Help),
        ("-i", CommandAction::Info),
        ("-m", CommandAction::Modules),
        ("-v", CommandAction::Version),
    ] {
        assert_eq!(parse(&["-S", "x:1", option]).action, action);
        assert_eq!(parse(&[option, "-S", "x:1"]).action, action);
    }
}

#[test]
fn a_document_root_without_a_server_is_ignored() {
    assert_eq!(
        parse(&["-t", "public", "-r", "echo 1;"]).action,
        CommandAction::Inline {
            code: "echo 1;".into(),
            arguments: Vec::new(),
        }
    );
}

#[test]
fn a_server_refuses_trace_options() {
    for arguments in [
        ["--trace", "App\\*", "-S", "x:1"],
        ["-S", "x:1", "--trace", "App\\*"],
    ] {
        let arguments = arguments.map(OsString::from);
        assert_eq!(
            Command::parse_ripht_run(&arguments),
            Err(CommandParseError::UnsupportedTraceAction)
        );
    }
}

#[test]
fn the_child_entry_is_an_option_until_the_program_is_named() {
    let entry = Some(OsString::from("App\\Task::run"));

    assert!(matches!(
        Command::parse(&["--child-entry=App\\Task::run".into(), "main.php".into()]),
        Err(CommandParseError::Option(_))
    ));

    for args in [
        &["--child-entry", "App\\Task::run", "main.php"][..],
        &["--child-entry=App\\Task::run", "-f", "main.php"],
        &[
            "-d",
            "memory_limit=64M",
            "--trace",
            "strlen",
            "--child-entry",
            "App\\Task::run",
            "main.php",
        ],
        &["--child-entry", "App\\Task::run", "-S", "x:1"],
        &["-S", "x:1", "-t", "public", "--child-entry=App\\Task::run"],
        &["-R", "echo 1;", "--child-entry", "App\\Task::run"],
    ] {
        let command = parse_ripht_run(args).expect("PHP command");
        assert_eq!(command.startup.child_entry, entry, "{args:?}");
    }

    let later = ["--child-entry", "App\\Task::run", "-S", "x:1"];
    for program in [
        &["main.php"][..],
        &["-f", "main.php"],
        &["-r", "echo 1;"],
        &["--"],
    ] {
        let command = parse_ripht_run(&[program, &later].concat()).expect("PHP command");
        assert_eq!(command.startup.child_entry, None, "{program:?}");
        let (CommandAction::Script { arguments, .. }
        | CommandAction::Inline { arguments, .. }
        | CommandAction::Stdin { arguments }) = command.action
        else {
            panic!("{program:?} runs no program");
        };
        assert_eq!(arguments, later.map(OsString::from), "{program:?}");
    }

    assert_eq!(
        parse_ripht_run(&["--child-entry"]),
        Err(CommandParseError::MissingOperand {
            option: "--child-entry"
        })
    );
}

#[test]
fn conflicting_modes_refuse_with_php_messages() {
    for (args, message) in [
        (
            &["-r", "echo 1;", "-f", "x.php"][..],
            "Either execute direct code, process stdin or use a file.",
        ),
        (
            &["-f", "a.php", "-f", "b.php"][..],
            "You can use -f only once.",
        ),
        (
            &["-r", "echo 1;", "-r", "echo 2;"][..],
            "You can use -r only once.",
        ),
        (
            &["-l", "-f", "a.php", "-f", "b.php"][..],
            "You can use -f only once.",
        ),
    ] {
        let args = args.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(
            Command::parse(&args),
            Err(CommandParseError::Parameter(message)),
            "{args:?}"
        );
    }
}

#[test]
fn errors_print_as_php_prints_them() {
    assert_eq!(
        option_error(1, 2, OptionErrorKind::NotFound(b'x')).to_string(),
        "Error in argument 1, char 2: option not found x"
    );
    assert_eq!(
        option_error(2, 2, OptionErrorKind::MissingOperand(b'r')).to_string(),
        "Error in argument 2, char 2: no argument for option r"
    );
    assert_eq!(
        CommandParseError::Parameter("You can use -f only once.").to_string(),
        "You can use -f only once."
    );
}

#[cfg(unix)]
#[test]
fn program_arguments_and_startup_operands_keep_non_utf8_bytes() {
    use std::os::unix::ffi::OsStringExt;

    let program_arg = OsString::from_vec(vec![b'a', 0xff, b'b']);
    let directive = OsString::from_vec(vec![b'f', b'o', b'o', b'=', 0xfe]);
    let config_path = OsString::from_vec(vec![b'c', 0xfd, b'f']);
    let args = vec![
        OsString::from("-c"),
        config_path.clone(),
        OsString::from("-d"),
        directive.clone(),
        OsString::from("-r"),
        OsString::from("echo 1;"),
        OsString::from("--"),
        program_arg.clone(),
    ];

    let command = Command::parse(&args).expect("non-UTF8 operands are accepted");

    assert_eq!(command.startup.ini, IniSelection::Path(config_path));
    assert_eq!(command.startup.directives, vec![directive]);
    assert_eq!(
        command.action,
        CommandAction::Inline {
            code: "echo 1;".into(),
            arguments: vec![program_arg],
        }
    );

    let inline_code = OsString::from_vec(vec![b'e', 0xfc]);
    let attached_directive = OsString::from_vec(vec![b'-', b'd', b'f', b'o', b'o', b'=', 0xfe]);
    let attached = Command::parse(&[
        OsString::from("-r"),
        inline_code.clone(),
        attached_directive,
    ])
    .expect("attached directive retains its bytes");

    assert_eq!(
        attached.startup.directives,
        vec![OsString::from_vec(vec![b'f', b'o', b'o', b'=', 0xfe])]
    );
    assert_eq!(
        attached.action,
        CommandAction::Inline {
            code: inline_code,
            arguments: Vec::new(),
        }
    );
}

#[test]
fn ini_takes_only_diff() {
    if ripht_php_sapi::PHP_VERSION_ID < 80500 {
        assert_eq!(
            parse(&["--ini=x"]).action,
            CommandAction::Ini { diff: false }
        );
        return;
    }
    assert_eq!(
        Command::parse(&["--ini=x".into()]),
        Err(CommandParseError::Parameter("Unknown argument for --ini"))
    );
}

/// The usage text is the linked PHP's own without `--repeat`, which Ripht
/// refuses, when that PHP's CLI is at hand.
#[test]
fn usage_is_the_linked_php_clis() {
    let Some(prefix) = std::env::var_os("RIPHT_PHP_SAPI_PREFIX") else {
        return;
    };
    let php = std::path::Path::new(&prefix).join("bin/php");
    if !php.is_file() {
        return;
    }
    let output = std::process::Command::new(php)
        .arg("-h")
        .output()
        .expect("the prefix's php runs");
    let stock = String::from_utf8(output.stdout)
        .expect("UTF-8 usage")
        .replace(
            "  --repeat <count> Repeat script execution <count> times.\n                   For internal purposes only.\n\n",
            "",
        );
    assert_eq!(stock, ripht::command::usage("php"));
}

#[test]
fn line_modes_parse_as_php_reads_them() {
    let command = parse(&["-B", "begin", "-R", "run", "-E", "end", "--", "a", "b"]);
    assert_eq!(
        command.action,
        CommandAction::LineLoop {
            begin: Some("begin".into()),
            each: Some(LineAction::Code("run".into())),
            end: Some("end".into()),
            arguments: vec!["a".into(), "b".into()],
        }
    );

    // A non-option after -F is a program argument, not a second script.
    let command = parse(&["-F", "line.php", "extra"]);
    assert_eq!(
        command.action,
        CommandAction::LineLoop {
            begin: None,
            each: Some(LineAction::Script("line.php".into())),
            end: None,
            arguments: vec!["extra".into()],
        }
    );
    assert_eq!(command.checked_script, Some("line.php".into()));

    let command = parse(&["-B", "begin"]);
    assert!(matches!(
        command.action,
        CommandAction::LineLoop { each: None, .. }
    ));
}

#[test]
fn source_modes_take_a_file_or_standard_input() {
    assert_eq!(
        parse(&["-w", "source.php"]).action,
        CommandAction::Strip {
            path: Some("source.php".into())
        }
    );
    assert_eq!(
        parse(&["-s"]).action,
        CommandAction::Highlight { path: None }
    );
    // The later of -w and -s wins, as php's mode switch does.
    assert_eq!(
        parse(&["-w", "-s", "source.php"]).action,
        CommandAction::Highlight {
            path: Some("source.php".into())
        }
    );
}

#[test]
fn hidden_arguments_clear_the_operands_php_reads_after_startup() {
    assert_eq!(
        parse(&["-H", "-r", "echo 1;"]).action,
        CommandAction::Inline {
            code: OsString::new(),
            arguments: Vec::new(),
        }
    );
    let command = parse(&["-H", "-F", "line.php"]);
    assert!(matches!(
        command.action,
        CommandAction::LineLoop { each: Some(LineAction::Script(ref path)), .. } if path.is_empty()
    ));
    assert_eq!(command.checked_script, Some("line.php".into()));
    assert_eq!(
        parse(&["-H", "script.php", "secret"]).action,
        CommandAction::Script {
            path: "script.php".into(),
            arguments: vec!["secret".into()],
        }
    );
    assert!(parse(&["-e", "script.php"]).startup.extended_info);
}

#[test]
fn line_and_source_mode_conflicts_use_phps_messages() {
    for (args, message) in [
        (
            &["-r", "x", "-R", "y"][..],
            "Either execute direct code, process stdin or use a file.",
        ),
        (
            &["-R", "x", "-F", "f.php"],
            "You can use -R or -F only once.",
        ),
        (&["-B", "x", "-B", "y"], "You can use -B only once."),
        (&["-E", "x", "-E", "y"], "You can use -E only once."),
        (
            &["-R", "x", "-f", "f.php"],
            "Either execute direct code, process stdin or use a file.",
        ),
        (
            &["-R", "x", "-s"],
            "Source highlighting only works for files.",
        ),
        (&["-r", "x", "-w"], "Source stripping only works for files."),
    ] {
        let args = args.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(
            matches!(Command::parse(&args), Err(CommandParseError::Parameter(found)) if found == message),
            "{args:?}"
        );
    }
}

#[test]
fn interactive_runs_in_place_of_a_script_and_conflicts_as_php_says() {
    let command = parse(&["-a", "script.php", "x"]);
    assert!(command.startup.interactive);
    assert_eq!(
        command.action,
        CommandAction::Interactive {
            script: Some("script.php".into()),
            arguments: vec!["x".into()],
        }
    );
    assert_eq!(command.checked_script, Some("script.php".into()));

    // -R and -F do not check for -a; the line loop runs after the banner.
    let command = parse(&["-a", "-R", "echo 1;"]);
    assert!(command.startup.interactive);
    assert!(matches!(command.action, CommandAction::LineLoop { .. }));

    for args in [
        &["-a", "-r", "x"][..],
        &["-a", "-B", "x"],
        &["-a", "-E", "x"],
        &["-r", "x", "-a"],
    ] {
        let args = args.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(
            matches!(
                Command::parse(&args),
                Err(CommandParseError::Parameter(message))
                    if message == "Either execute direct code, process stdin or use a file."
            ),
            "{args:?}"
        );
    }
}
