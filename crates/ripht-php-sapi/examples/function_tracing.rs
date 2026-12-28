//! Manual PHP function-call tracing at the SAPI layer using
//! `SapiConfig::function_tracing(true)`, `automatic_trace_sessions(false)`,
//! `Engine::set_trace_patterns`, and `Call::begin_trace_session` /
//! `Call::finish_trace_session`.
//!
//! Run from the workspace root with `RIPHT_PHP_SAPI_PREFIX` set:
//! `cargo run -p ripht-php-sapi --example function_tracing`

use std::ffi::c_void;
use std::fs;

use ripht_php_sapi::native::{
    ArgInfo, Function, NativeError, NativeType, PhpValue, ReturnValue,
};
use ripht_php_sapi::{CliRequest, Engine, SapiConfig, TracePatterns, native};

static BEGIN_ARGINFO: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Int, 0)];
static FINISH_ARGINFO: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::String, 1),
    ArgInfo::required(c"session".as_ptr(), NativeType::Int),
];

unsafe extern "C" fn demo_trace_begin(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP passes valid pointers for this native call; `invoke`
    // catches panics and writes the fallback value.
    let _ = unsafe {
        native::invoke(execute_data, return_value, PhpValue::Null, |call| {
            call.ensure_arg_count(0)?;
            let session = call
                .begin_trace_session()
                .map_err(|_| NativeError::Panic)?;
            let session =
                i64::try_from(session).map_err(|_| NativeError::Panic)?;
            Ok(PhpValue::Int(session))
        })
    };
}

unsafe extern "C" fn demo_trace_finish(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP passes valid pointers for this native call; `session` is
    // copied out before C releases the session.
    let _ = unsafe {
        native::invoke(
            execute_data,
            return_value,
            PhpValue::String(Vec::new()),
            |call| {
                call.ensure_arg_count(1)?;
                let session = call.arg_value(1)?.int()?;
                let session = u64::try_from(session).map_err(|_| {
                    NativeError::TypeMismatch {
                        index: 1,
                        expected: "a non-negative int",
                        actual: "int",
                    }
                })?;
                let trace = call
                    .finish_trace_session(session)
                    .map_err(|_| NativeError::Panic)?;

                let mut summary = format!(
                    "captured {} calls (dropped={}, unbalanced={})\n",
                    trace.calls(),
                    trace.dropped(),
                    trace.unbalanced(),
                );
                for node in trace.nodes() {
                    summary.push_str(&format!(
                        "{}{} ({} ns)\n",
                        "  ".repeat(node.depth as usize),
                        node.name,
                        node.elapsed_ns,
                    ));
                }
                Ok(PhpValue::String(summary.into_bytes()))
            },
        )
    };
}

fn native_functions() -> &'static [Function] {
    static FUNCTIONS: [Function; 2] = [
        // SAFETY: static C names and arginfo live for the process; handlers use
        // `native::invoke` to contain panics.
        unsafe {
            Function::new_unchecked(
                c"demo_trace_begin".as_ptr(),
                demo_trace_begin,
                BEGIN_ARGINFO.as_ptr().cast(),
                0,
            )
        },
        // SAFETY: as above.
        unsafe {
            Function::new_unchecked(
                c"demo_trace_finish".as_ptr(),
                demo_trace_finish,
                FINISH_ARGINFO.as_ptr().cast(),
                1,
            )
        },
    ];
    &FUNCTIONS
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    native::Registrations::new()
        .functions(native_functions())
        .configure(
            SapiConfig::new()
                .ignore_php_ini(true)
                .function_tracing(true)
                .automatic_trace_sessions(false),
        )?;
    Engine::start()?;
    Engine::set_trace_patterns(
        &TracePatterns::new()
            .include("step_*")
            .include("json_encode"),
    )?;

    let temp = tempfile::tempdir()?;
    let script = temp
        .path()
        .join("manual_trace.php");
    fs::write(
        &script,
        r#"<?php

declare(strict_types=1);

function step_inner(int $value): string
{
    return json_encode(['value' => $value], JSON_THROW_ON_ERROR);
}

function step_outer(int $value): string
{
    return step_inner($value * 2);
}

$session = demo_trace_begin();
$json = step_outer(21);
$summary = demo_trace_finish($session);

echo "json: {$json}\n{$summary}";
"#,
    )?;

    let result = Engine::execute(CliRequest::new().build(&script)?)?;
    let output = result.text();
    print!("{output}");

    let expected = [
        "json: {\"value\":42}",
        "captured 3 calls",
        "step_outer",
        "  step_inner",
        "    json_encode",
    ];
    if let Some(missing) = expected
        .iter()
        .find(|line| !output.contains(**line))
    {
        return Err(format!("the trace has no {missing:?}").into());
    }

    Ok(())
}
