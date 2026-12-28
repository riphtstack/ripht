//! A host class in a namespace resolves like a PHP class of that namespace.
//!
//! Its own test binary: classes are configured before the first `start()`,
//! and PHP boots once per process.

use std::fs;
use std::os::raw::c_void;

use ripht_php_sapi::native::{
    self, ArgInfo, Class, Function, NativeType, PhpValue, ReturnValue,
};
use ripht_php_sapi::{CliRequest, Engine, ExecutionResult, SapiConfig};

unsafe extern "C" fn zim_make(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    let _ = unsafe {
        native::invoke_throwing(execute_data, return_value, |_| {
            Ok(PhpValue::string(b"cedar-cable".to_vec()))
        })
    };
}

static MAKE_ARGS: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::String, 0)];

static METHODS: [Function; 2] = [
    // SAFETY: the name and arginfo are immutable statics with process
    // lifetime, and the handler uses PHP's calling convention.
    unsafe {
        Function::static_method_unchecked(
            c"make".as_ptr(),
            zim_make,
            MAKE_ARGS.as_ptr() as *const c_void,
            0,
        )
    },
    Function::end(),
];

static CLASSES: [Class; 1] = [Class {
    name: c"Acme\\Text\\Slugger",
    methods: &METHODS,
}];

fn run(source: &str) -> ExecutionResult {
    let dir = tempfile::tempdir().expect("temporary directory");
    let script = dir.path().join("script.php");
    fs::write(&script, source).expect("script written");

    Engine::execute(
        CliRequest::new()
            .build(&script)
            .expect("request"),
    )
    .expect("script ran")
}

#[test]
fn a_namespaced_host_class_resolves_inside_its_namespace() {
    native::Registrations::new()
        .classes(&CLASSES)
        .configure(SapiConfig::new())
        .expect("classes configured before start");
    Engine::configure(SapiConfig::new())
        .expect("configure before the first start");

    let resolved = run(r#"<?php
        namespace Acme\Text;
        echo json_encode([
            Slugger::make(),
            class_exists('acme\text\slugger'),
            class_exists('\ACME\TEXT\SLUGGER'),
        ]);"#);
    assert_eq!(
        resolved.text(),
        r#"["cedar-cable",true,true]"#,
        "{:?}",
        resolved
            .errors()
            .collect::<Vec<_>>()
    );

    let redeclared = run(r#"<?php
        namespace Acme\Text;
        class Slugger {}
        echo 'compiled';"#);
    assert!(
        !redeclared
            .text()
            .contains("compiled")
    );
    assert!(
        redeclared
            .errors()
            .any(|error| error
                .message
                .contains(r"declare class Acme\Text\Slugger")),
        "{:?}",
        redeclared
            .errors()
            .collect::<Vec<_>>()
    );
}
