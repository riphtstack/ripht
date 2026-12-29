//! Zend's deferred signals work inside the embedded engine.
//!
//! A signal that arrives while PHP blocks interruptions is queued and runs
//! when they are unblocked. That queue exists only once `zend_signal_startup`
//! has run before `sapi_startup`, as the embed and CLI SAPIs do; without it
//! the signal is dropped and unblocking reads an empty queue.
//!
//! Its own binary: the test hook is compiled only with `engine-test-hooks`.

#![cfg(unix)]

use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicUsize, Ordering};

use ripht_php_sapi::native::{
    ArgInfo, Function, NativeType, PhpValue, ReturnValue,
};
use ripht_php_sapi::{CliRequest, Engine, SapiConfig, native};

unsafe extern "C" {
    fn ripht_test_signal_in_critical_section(signo: c_int) -> c_int;
}

static RETURNS_INT: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Int, 0)];
static RETURNS_NULL: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Null, 0)];

unsafe extern "C" fn zif_ripht_test_signal(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation;
    // `invoke_throwing` contains every panic.
    let _ = unsafe {
        native::invoke_throwing(execute_data, return_value, |_| {
            // A request is running on this thread, so Zend's signal state is
            // active; the enclosing block is the unsafe context.
            Ok(PhpValue::Int(i64::from(
                ripht_test_signal_in_critical_section(libc::SIGUSR1),
            )))
        })
    };
}

static HOST_HITS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn count_host_signal(_: c_int) {
    HOST_HITS.fetch_add(1, Ordering::SeqCst);
}

unsafe extern "C" fn zif_ripht_test_raise(
    execute_data: *mut c_void,
    return_value: *mut ReturnValue,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation;
    // `invoke_throwing` contains every panic.
    let _ = unsafe {
        native::invoke_throwing(execute_data, return_value, |_| {
            // The host installed a handler for this signal.
            libc::raise(libc::SIGUSR2);
            Ok(PhpValue::Null)
        })
    };
}

fn functions() -> &'static [Function] {
    static FUNCTIONS: [Function; 2] = [
        // SAFETY: the name and arginfo are process-lifetime statics, and the
        // handler uses the PHP native ABI with its own failure path.
        unsafe {
            Function::new_unchecked(
                c"ripht_test_signal".as_ptr(),
                zif_ripht_test_signal,
                RETURNS_INT.as_ptr().cast(),
                0,
            )
        },
        // SAFETY: as above.
        unsafe {
            Function::new_unchecked(
                c"ripht_test_raise".as_ptr(),
                zif_ripht_test_raise,
                RETURNS_NULL.as_ptr().cast(),
                0,
            )
        },
    ];
    &FUNCTIONS
}

#[test]
fn a_signal_raised_while_interruptions_are_blocked_runs_when_they_unblock() {
    native::Registrations::new()
        .functions(functions())
        .configure(SapiConfig::new())
        .expect("configure precedes start");
    Engine::start().expect("the engine starts");

    for _ in 0..3 {
        let result = Engine::execute_cli(
            CliRequest::new().build_inline("echo ripht_test_signal();"),
        )
        .expect("a request runs");
        assert_eq!(result.text(), "1");
    }

    // A handler the host installs after startup keeps receiving its signal:
    // requests do not restore the dispositions PHP saw at startup.
    // SAFETY: installs a handler that only touches an atomic counter.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction =
            count_host_signal as extern "C" fn(c_int) as usize;
        assert_eq!(
            libc::sigaction(libc::SIGUSR2, &action, std::ptr::null_mut()),
            0
        );
    }
    for _ in 0..3 {
        let result = Engine::execute_cli(
            CliRequest::new().build_inline("ripht_test_raise();"),
        )
        .expect("a request runs");
        assert_eq!(result.status(), 200);
    }
    assert_eq!(HOST_HITS.load(Ordering::SeqCst), 3);
    // SAFETY: reads the current disposition without changing it.
    let installed = unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        assert_eq!(
            libc::sigaction(libc::SIGUSR2, std::ptr::null(), &mut current),
            0
        );
        current.sa_sigaction
    };
    assert_eq!(
        installed, count_host_signal as extern "C" fn(c_int) as usize,
        "a request replaced the host's own handler"
    );
}
