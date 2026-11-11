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

use std::os::raw::c_void;
use std::path::PathBuf;

use ripht_php_sapi::native::{
    self, ArgInfo, Function, NativeType, OwnedFunction, PhpValue, ReturnValue,
};
use ripht_php_sapi::{CliRequest, RiphtSapi, SapiConfig};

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
fn preload_runs_before_natives_answer_and_both_kinds_answer_after() {
    let directory = tempfile::Builder::new()
        .prefix("ripht-owned-preload-")
        .tempdir()
        .unwrap();
    let out = directory
        .path()
        .join("preload.json");
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/owned_preload.php");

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

    native::configure_owned(config, &CLASSIC, vec![owned])
        .expect("configure precedes the first start()");
    RiphtSapi::start().expect("the engine starts and preloads");

    // PHP 8.4's OPcache starts only under an allow-listed SAPI, and `embed` is
    // not one (`accel_find_sapi`, ext/opcache/ZendAccelerator.c); 8.5 dropped
    // the list. Without OPcache nothing preloads, and the natives still answer.
    if ripht_php_sapi::PHP_VERSION_ID < 80500 {
        assert!(!out.exists(), "PHP 8.4 preloaded under the embed SAPI");
        let result = RiphtSapi::execute_cli(CliRequest::new().build_inline(
            "echo json_encode([function_exists('opcache_get_status') && opcache_get_status(false) !== false, owned_preload(), owned_preload_classic()]);",
        ))
        .expect("a request runs");
        assert_eq!(
            result.body_string(),
            r#"[false,"preload-captured","classic"]"#
        );
        return;
    }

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

    let result = RiphtSapi::execute_cli(CliRequest::new().build_inline(
        "echo json_encode([opcache_get_status(false)['preload_statistics']['memory_consumption'] > 0, owned_preload(), owned_preload_classic()]);",
    ))
    .expect("a request runs");

    assert_eq!(
        result.body_string(),
        r#"[true,"preload-captured","classic"]"#
    );
}
