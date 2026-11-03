#![cfg(feature = "run")]

use std::ffi::OsString;

use ripht::Command;
use ripht::command::{
    CommandAction, CommandExecutionError, CommandParseError, CommandStartup, IniSelection,
    PreparedCommand, ReflectionTarget,
};

fn parse(args: &[&str]) -> Command {
    let args = args.iter().map(OsString::from).collect::<Vec<_>>();

    Command::parse(&args).expect("supported PHP command")
}

fn parse_with_trace(args: &[&str]) -> Result<Command, CommandParseError> {
    let args = args.iter().map(OsString::from).collect::<Vec<_>>();

    Command::parse_with_trace(&args)
}

#[test]
fn trace_options_are_opt_in_and_keep_php_startup_order() {
    assert!(matches!(
        Command::parse(&["--trace=App\\*".into(), "script.php".into()]),
        Err(CommandParseError::UnknownOption { .. })
    ));

    let command = parse_with_trace(&[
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
        parse_with_trace(&["--trace-exclude=helper", "script.php"]),
        Err(CommandParseError::TraceRequiresInclude)
    );

    for action in ["-i", "-m", "-l", "--version", "--rf=strlen"] {
        assert_eq!(
            parse_with_trace(&["--trace=strlen", action]),
            Err(CommandParseError::UnsupportedTraceAction),
            "{action}"
        );
    }

    assert_eq!(
        parse_with_trace(&["--trace=", "script.php"]),
        Err(CommandParseError::MissingOperand { option: "--trace" })
    );

    for next in ["--trace-exclude=helper", "--", "-n"] {
        assert_eq!(
            parse_with_trace(&["--trace", next, "script.php"]),
            Err(CommandParseError::MissingOperand { option: "--trace" }),
            "{next}"
        );
    }

    assert_eq!(
        parse_with_trace(&["--trace-exclude", "--trace=helper", "script.php"]),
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
        let command = parse_with_trace(&args).expect("PHP arguments");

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

    let stdin = parse_with_trace(&["--", "--trace=argument"]).expect("stdin argument");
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
        Command::parse_with_trace(&["--trace".into(), invalid.clone(), "script.php".into()]),
        Err(CommandParseError::NonUnicodeTracePattern)
    );

    let command = Command::parse_with_trace(&[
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
fn lint_accepts_stdin_bare_script_and_explicit_file() {
    assert_eq!(parse(&["-l"]).action, CommandAction::Lint { path: None });
    assert_eq!(
        parse(&["-l", "script.php"]).action,
        CommandAction::Lint {
            path: Some("script.php".into()),
        }
    );
    assert_eq!(
        parse(&["-f", "script.php", "-l"]).action,
        CommandAction::Lint {
            path: Some("script.php".into()),
        }
    );
    assert_eq!(
        parse(&["-l", "-fscript.php"]).action,
        CommandAction::Lint {
            path: Some("script.php".into()),
        }
    );
}

#[test]
fn diagnostics_and_reflection_are_typed() {
    assert_eq!(parse(&["-i"]).action, CommandAction::Info);
    assert_eq!(parse(&["-m"]).action, CommandAction::Modules);
    assert_eq!(parse(&["--ini"]).action, CommandAction::Ini { diff: false });
    assert_eq!(
        parse(&["--ini=diff"]).action,
        CommandAction::Ini { diff: true }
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
fn attached_empty_reflection_operands_are_missing() {
    for (option, target) in [
        ("--rf", ReflectionTarget::Function),
        ("--rc", ReflectionTarget::Class),
        ("--re", ReflectionTarget::Extension),
        ("--ri", ReflectionTarget::ExtensionInfo),
        ("--rz", ReflectionTarget::ZendExtension),
    ] {
        assert_eq!(
            Command::parse(&[format!("{option}=").into()]),
            Err(CommandParseError::MissingOperand { option })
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
        CommandAction::Info.prepare(std::path::Path::new(".")),
        Ok(PreparedCommand::Native(_))
    ));
    assert!(matches!(
        CommandAction::Ini { diff: false }.prepare(std::path::Path::new(".")),
        Err(CommandExecutionError::UnsupportedAction)
    ));
    assert!(matches!(
        CommandAction::Script {
            path: "missing-script.php".into(),
            arguments: Vec::new(),
        }
        .prepare(std::path::Path::new(".")),
        Err(CommandExecutionError::Request(_))
    ));
}

#[test]
fn first_inspection_option_precedes_program_execution() {
    assert_eq!(parse(&["-i", "-r", "echo 1;"]).action, CommandAction::Info);
    assert_eq!(parse(&["-r", "echo 1;", "-i"]).action, CommandAction::Info);
    assert_eq!(parse(&["-m", "-v"]).action, CommandAction::Modules);
    assert_eq!(parse(&["-v", "-m"]).action, CommandAction::Version);
    assert_eq!(parse(&["-h", "-i"]).action, CommandAction::Info);
    assert_eq!(parse(&["--help", "-m"]).action, CommandAction::Modules);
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

#[test]
fn errors_identify_missing_unknown_unsupported_and_conflicting_options() {
    assert_eq!(
        Command::parse(&["-d".into()]),
        Err(CommandParseError::MissingOperand { option: "-d" })
    );
    assert_eq!(
        Command::parse(&["-z".into()]),
        Err(CommandParseError::UnknownOption {
            option: "-z".into(),
        })
    );
    assert_eq!(
        Command::parse(&["-S".into()]),
        Err(CommandParseError::UnsupportedOption {
            option: "-S".into(),
        })
    );
    assert_eq!(
        Command::parse(&["-r".into(), "echo 1;".into(), "-f".into(), "x.php".into()]),
        Err(CommandParseError::ConflictingModes)
    );
    assert_eq!(
        Command::parse(&["-f".into(), "a.php".into(), "-f".into(), "b.php".into()]),
        Err(CommandParseError::DuplicateMode { option: "-f" })
    );
    assert_eq!(
        Command::parse(&["-r".into(), "echo 1;".into(), "-r".into(), "echo 2;".into()]),
        Err(CommandParseError::DuplicateMode { option: "-r" })
    );
    assert_eq!(
        Command::parse(&[
            "-l".into(),
            "-f".into(),
            "a.php".into(),
            "-f".into(),
            "b.php".into(),
        ]),
        Err(CommandParseError::DuplicateMode { option: "-f" })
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
