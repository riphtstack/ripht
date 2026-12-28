#![cfg(all(feature = "serve", feature = "native-functions"))]

//! The recipe for an application that owns its worker: it configures the SAPI
//! itself from the registry instead of calling `run_application_worker_with`.
//!
//! The SAPI is process-global and configurable once, before the engine
//! initializes, so this file holds exactly one test.

use std::ffi::c_void;
use std::fs;

use ripht::Engine;
use ripht::PhpValue;
use ripht::advanced::execution::SapiConfig;
use ripht::advanced::execution::native::{self, ArgInfo, Function, NativeType, ReturnValue};
use ripht::advanced::extension::{Router, native_functions, route_mounts};
use ripht::advanced::serve::MountPrefix;
use ripht::execution::WebRequest;
use ripht::extension::{
    Capability, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName,
    ExtensionRegistry, ExtensionSet, ExtensionVersion,
};
use tempfile::TempDir;

unsafe extern "C" fn zif_ripht_custom_worker(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation;
    // `invoke` validates them and contains Rust panics.
    let _ = unsafe {
        native::invoke(execute_data, return_value, PhpValue::Null, |_call| {
            Ok(PhpValue::string(b"custom-worker-ok".to_vec()))
        })
    };
}

static ARGINFO: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::String, 0)];

static FUNCTIONS: [Function; 1] = [
    // SAFETY: the name and arginfo point to immutable static data, and the
    // handler uses PHP's native function calling convention.
    unsafe {
        Function::new_unchecked(
            c"ripht_custom_worker".as_ptr(),
            zif_ripht_custom_worker,
            ARGINFO.as_ptr().cast(),
            0,
        )
    },
];

struct Both;

impl EngineExtension for Both {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(
            ExtensionName::new("both").expect("the extension name is valid"),
            ExtensionVersion::new(1, 0, 0),
        )
        .declares(Capability::Host)
        .declares(Capability::PhpNative)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        registry
            .host()?
            .mount(MountPrefix::new("/both/one")?, Router::new())?;
        registry
            .host()?
            .mount(MountPrefix::new("/both/two")?, Router::new())?;

        registry.php()?.functions(&FUNCTIONS)
    }
}

#[test]
fn a_consumer_that_owns_its_worker_configures_the_sapi_from_the_registry() {
    let registered = ExtensionSet::default()
        .extension(Both)
        .build()
        .expect("the extension registers");

    native::Registrations::new()
        .functions(native_functions(&registered))
        .configure(SapiConfig::new().sapi_name("cli"))
        .expect("the SAPI is configured before the engine starts");

    let directory = TempDir::new().expect("create the script directory");
    let script = directory.path().join("custom_worker.php");

    fs::write(&script, "<?php echo ripht_custom_worker();").expect("write the script");

    Engine::start().expect("initialize the engine");
    let request = WebRequest::get().build(script).expect("build the request");
    let result = ripht::run(request).expect("execute the script");

    assert_eq!(result.exit_status(), 0);
    assert!(!result.has_errors());
    assert_eq!(result.text(), "custom-worker-ok");

    let prefixes: Vec<String> = route_mounts(&registered)
        .iter()
        .map(|mount| mount.prefix().to_string())
        .collect();

    assert_eq!(prefixes, ["/both/one", "/both/two"]);
}
