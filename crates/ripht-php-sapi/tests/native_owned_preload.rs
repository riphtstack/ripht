//! An `opcache.preload` script and owned natives.
//!
//! Its own test binary: natives and INI are configured before the first
//! `start()`, and PHP boots once per process. It proves that a preload script
//! runs under opcache with owned natives configured, that a native called
//! from preload, classic or owned, is refused and returns `null` without
//! raising (the engine is not ready until `php_module_startup` returns), and
//! that the post-startup callback Ripht chains still binds the closures under
//! opcache's own callback, since both natives answer once started. That the
//! binding runs before preload is not observable here: it follows from
//! opcache calling the callback it replaced (`accel_post_startup`,
//! `ext/opcache/ZendAccelerator.c:3452`) before it preloads (`:3672`).

mod support;

use std::os::raw::c_void;

use ripht_php_sapi::native::{
    self, ArgInfo, Function, NativeType, OwnedFunction, PhpValue, ReturnValue,
};
use ripht_php_sapi::{CliRequest, Engine, SapiConfig};
use support::php_script_path;

static NO_ARGS: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Mixed, 0)];

unsafe extern "C" fn zif_owned_preload_classic(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    let _ = unsafe {
        native::invoke(execute_data, return_value, PhpValue::Null, |_| {
            Ok(PhpValue::from("classic"))
        })
    };
}

static CLASSIC: [Function; 1] = [
    // SAFETY: the name and arginfo are immutable statics with process
    // lifetime, and the handler uses PHP's calling convention.
    unsafe {
        Function::new_unchecked(
            c"owned_preload_classic".as_ptr(),
            zif_owned_preload_classic,
            NO_ARGS.as_ptr() as *const c_void,
            0,
        )
    },
];

#[test]
#[cfg_attr(
    windows,
    ignore = "opcache refuses opcache.preload on Windows: \"Preloading is not supported on Windows\""
)]
fn preload_runs_before_natives_answer_and_both_kinds_answer_after() {
    let directory = tempfile::Builder::new()
        .prefix("ripht-owned-preload-")
        .tempdir()
        .unwrap();
    let out = directory
        .path()
        .join("preload.json");
    let script = php_script_path("owned_preload.php");

    // SAFETY: the engine has not started and this binary runs one test, so no
    // other thread reads the environment.
    unsafe {
        std::env::set_var("RIPHT_TEST_PRELOAD_OUT", &out);
    }

    let captured = String::from("preload-captured");
    // SAFETY: `NO_ARGS` is a static holding one `ArgInfo::return_type` row.
    let owned = unsafe {
        OwnedFunction::new(
            c"owned_preload",
            &NO_ARGS,
            0,
            PhpValue::Null,
            move |_| Ok(PhpValue::from(captured.as_str())),
        )
    }
    .expect("owned_preload builds");
    let config = SapiConfig::new()
        .ini_entry("opcache.enable", "1")
        .ini_entry("opcache.preload", script.to_string_lossy());

    native::Registrations::new()
        .functions(&CLASSIC)
        .owned_functions(vec![owned])
        .configure(config)
        .expect("configure precedes the first start()");
    Engine::start().expect("the engine starts and preloads");

    let preloaded = std::fs::read_to_string(&out).unwrap_or_else(|error| {
        panic!("the preload script wrote nothing: {error}")
    });
    let preloaded: serde_json::Value =
        serde_json::from_str(&preloaded).expect("the preload wrote JSON");

    assert_eq!(
        preloaded,
        serde_json::json!({
            "direct": null,
            "first_class": null,
            "classic": null,
        })
    );

    let result = Engine::execute_cli(CliRequest::new().build_inline(
        "echo json_encode([opcache_get_status(false)['preload_statistics']['memory_consumption'] > 0, owned_preload(), owned_preload_classic()]);",
    ))
    .expect("a request runs");

    assert_eq!(result.text(), r#"[true,"preload-captured","classic"]"#);
}
