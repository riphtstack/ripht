#![cfg(feature = "run")]

use std::ffi::OsString;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;

use ripht::Engine;
use ripht::advanced::execution::SapiConfig;
#[cfg(unix)]
use ripht::command::CommandParseError;
use ripht::command::{CommandAction, ReflectionTarget};

#[cfg(unix)]
fn stock_php() -> Option<PathBuf> {
    let binary = PathBuf::from(std::env::var_os("RIPHT_STOCK_PHP")?);
    let canonical = std::fs::canonicalize(&binary).expect("stock PHP binary must be readable");
    let name = canonical
        .file_name()
        .and_then(|name| name.to_str())
        .expect("stock PHP binary name must be UTF-8");

    assert!(name == "php" || name.starts_with("php8"));

    Some(binary)
}

fn reflect(target: ReflectionTarget, name: OsString) -> (i32, Vec<u8>) {
    let command = CommandAction::Reflection { target, name }
        .prepare(Path::new("."))
        .expect("prepare reflection command");
    let result = command.execute().expect("execute reflection command");

    (result.exit_status(), result.body().to_vec())
}

#[test]
fn reflection_modes_match_php_cli_output_and_failure_shapes() {
    Engine::configure(
        SapiConfig::new()
            .sapi_name("cli")
            .pretty_name("Command Line Interface")
            .phpinfo_as_text(true),
    )
    .expect("configure PHP CLI engine");
    Engine::start().expect("start PHP CLI engine");

    let (status, function) = reflect(ReflectionTarget::Function, "strlen".into());
    assert_eq!(status, 0);
    assert!(function.starts_with(b"Function [ <internal:Core> function strlen ]"));
    assert!(function.ends_with(b"}\n\n"));

    let (status, method) = reflect(ReflectionTarget::Function, "DateTime::format".into());
    assert_eq!(status, 0);
    assert!(method.starts_with(b"Method [ <internal:date"));
    assert!(
        method
            .windows(b"public method format".len())
            .any(|window| window == b"public method format")
    );
    assert!(
        !method
            .windows(b"Deprecated".len())
            .any(|window| window == b"Deprecated")
    );

    let (status, class) = reflect(ReflectionTarget::Class, "Exception".into());
    assert_eq!(status, 0);
    assert!(class.starts_with(b"Class [ <internal:Core> class Exception"));

    let (status, extension) = reflect(ReflectionTarget::Extension, "date".into());
    assert_eq!(status, 0);
    assert!(extension.starts_with(b"Extension [ <persistent> extension"));

    let (status, zend_extension) = reflect(ReflectionTarget::ZendExtension, "Zend OPcache".into());
    assert_eq!(status, 0);
    assert!(zend_extension.starts_with(b"Zend Extension [ Zend OPcache"));

    let (status, module_info) = reflect(ReflectionTarget::ExtensionInfo, "DATE".into());
    assert_eq!(status, 0);
    assert!(module_info.starts_with(b"\ndate\n\ndate/time support => enabled"));
    assert!(!module_info.starts_with(b"Extension ["));

    let (status, main_info) = reflect(ReflectionTarget::ExtensionInfo, "main".into());
    assert_eq!(status, 0);
    assert!(main_info.starts_with(b"\nDirective => Local Value => Master Value\n"));

    let (status, missing) = reflect(ReflectionTarget::ExtensionInfo, "missing_module".into());
    assert_eq!(status, 1);
    assert_eq!(missing, b"Extension 'missing_module' not present.\n");

    let (status, missing) = reflect(ReflectionTarget::Function, "missing_function".into());
    assert_eq!(status, 1);
    assert_eq!(
        missing,
        b"Exception: Function missing_function() does not exist\n"
    );

    let (status, missing_method) = reflect(
        ReflectionTarget::Function,
        "DateTime::missing_method".into(),
    );
    assert_eq!(status, 1);
    assert_eq!(
        missing_method,
        b"Exception: Method DateTime::missing_method() does not exist\n"
    );

    let (status, injection) = reflect(
        ReflectionTarget::Function,
        r#"strlen"); echo "INJECTED"; //"#.into(),
    );
    assert_eq!(status, 1);
    assert!(
        !injection
            .windows(b"INJECTED\n".len())
            .any(|window| window == b"INJECTED\n")
    );

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;

        let name = OsString::from_vec(vec![b'f', 0xff, b'o']);
        let (status, output) = reflect(ReflectionTarget::Function, name);

        assert_eq!(status, 1);
        assert!(output.windows(3).any(|window| window == [b'f', 0xff, b'o']));
    }

    #[cfg(unix)]
    {
        let stock = stock_php();

        for option in ["--rf", "--rc", "--re", "--ri", "--rz"] {
            let attached = format!("{option}=");
            let parsed = ripht::Command::parse(&[attached.clone().into()]);

            assert!(
                matches!(
                    parsed,
                    Err(CommandParseError::Option(ripht::command::OptionError {
                        argument: 1,
                        char: 1,
                        kind: ripht::command::OptionErrorKind::MissingOperand(b'-'),
                    }))
                ),
                "{option}: {parsed:?}"
            );

            if let Some(stock) = &stock {
                let output = std::process::Command::new(stock)
                    .arg(&attached)
                    .output()
                    .expect("stock PHP reflection option must run");

                assert_eq!(output.status.code(), Some(1));
                assert!(
                    output
                        .stderr
                        .windows(b"no argument for option -".len())
                        .any(|window| { window == b"no argument for option -" })
                );
                assert!(output.stdout.starts_with(b"Usage: php "));
            }
        }
    }
}
