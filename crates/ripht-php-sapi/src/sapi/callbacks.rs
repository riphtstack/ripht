//! C-ABI callbacks wired into PHP's `sapi_module_struct`.
//!
//! PHP invokes these functions during module startup and active requests to
//! write output, send headers, read POST bodies and cookies, populate
//! `$_SERVER`, log messages, and resolve `getenv()`.
//!
//! # Safety invariants
//!
//! - **Single caller**: Non-ZTS PHP executes one request at a time.
//! - **Context lifetime**: `sapi_globals.server_context` points to the boxed
//!   [`ServerContext`] only between `php_request_startup` and
//!   `php_request_shutdown`.
//! - **Panic containment**: Every callback wraps its Rust body in
//!   [`contain_panic`] (`catch_unwind`) so no panic crosses back into C. Any
//!   contained panic is recorded on the active [`ServerContext`] and exposed
//!   via [`ExecutionResult::callback_panics`](crate::ExecutionResult::callback_panics)
//!   and [`ExecutionReport::callback_panics`](crate::ExecutionReport::callback_panics).
//! - **Pointer lifetime**: Pointers supplied by PHP are borrowed only for the
//!   duration of the callback.
//! - **Bailout containment**: No Rust callback directly invokes a PHP function
//!   that can `longjmp`. Output-buffer teardown, header sends, `$_SERVER`
//!   registration, and a host's setting changes go through C shims in
//!   `csrc/ripht_bailout.c` that latch any fatal error and re-raise it after
//!   Rust returns. `csrc/ripht_bailout.h` lists where.

#![allow(clippy::missing_safety_doc)]

use std::ffi::{CStr, CString};
use std::io::Write as _;
use std::os::raw::{c_char, c_double, c_int, c_void};

#[cfg(feature = "tracing")]
use tracing::{debug, error, info, trace, warn};

use super::RESOLVED_CONFIG;
use super::ffi;
use super::server_context::ServerContext;
#[cfg(feature = "tracing")]
use crate::execution::SyslogLevel;
use crate::execution::{ExecutionMessage, ResponseHeader};

const HTTP_STATUS_MIN: i32 = 100;
const HTTP_STATUS_MAX: i32 = 599;
const HTTP_STATUS_FALLBACK: u16 = 500;

/// The active request's context, or `None` outside a request.
///
/// # Safety
///
/// The caller runs on the thread that holds the engine, and is done with the
/// reference when it returns to PHP.
pub(crate) unsafe fn get_context<'a>() -> Option<&'a ServerContext> {
    // SAFETY: `sapi_globals.server_context` is null or the boxed context the
    // executor installed, which teardown takes back only after request
    // shutdown, when no callback runs. Until then every reference to it is
    // shared, so a callback inside another callback's call, as when a sink's
    // setting change makes the script's error handler echo, may use it too:
    // what callbacks change is in the context's `Cell`s and `RefCell`s.
    unsafe {
        ffi::sapi_globals
            .server_context
            .cast::<ServerContext>()
            .as_ref()
    }
}

/// Panic boundary for callback bodies.
///
/// Runs `body` under `catch_unwind` so a panic never crosses into C. A
/// contained panic is recorded on the active [`ServerContext`] under `site`
/// — the recording itself is panic-guarded, best effort — and `default` is
/// returned in the body's place.
unsafe fn contain_panic<T>(
    site: &'static str,
    default: T,
    body: impl FnOnce() -> T,
) -> T {
    // SAFETY: The caller invokes this boundary while PHP owns the active
    // request. Any context pointer returned here remains valid until the
    // callback returns, including while recording a contained panic.
    unsafe {
        super::forget_panic_or_else(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)),
            || {
                super::forget_panic_or_else(
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                        || {
                            if let Some(ctx) = get_context() {
                                ctx.record_callback_panic(site);
                            }
                        },
                    )),
                    || (),
                );

                default
            },
        )
    }
}

/// Finishes the active request's response from a native while the script
/// keeps running: `fastcgi_finish_request()` from Rust.
pub(super) fn finish_current_request() -> bool {
    // SAFETY: the output and header calls run in C, which latches a fatal
    // error for the native's C trampoline to re-raise.
    ripht_sapi_finish_request_begin() != 0
        && unsafe { ffi::ripht_sapi_finish_output() }
        && ripht_sapi_finish_request_end() != 0
}

/// Whether the active request may finish its response now; the first half of
/// `fastcgi_finish_request()` (`csrc/ripht_bailout.c`).
#[unsafe(no_mangle)]
pub extern "C" fn ripht_sapi_finish_request_begin() -> c_int {
    let Ok(_entry) = super::enter_native_callback() else {
        return 0;
    };
    // SAFETY: the native's engine entry is held, so the request context is
    // the active one.
    unsafe {
        contain_panic("finish_current_request", 0, || {
            get_context()
                .map_or(0, |ctx| c_int::from(ctx.can_finish_response()))
        })
    }
}

/// Finishes the response once the output buffers ended and the headers went
/// out; the second half of `fastcgi_finish_request()`.
#[unsafe(no_mangle)]
pub extern "C" fn ripht_sapi_finish_request_end() -> c_int {
    let Ok(_entry) = super::enter_native_callback() else {
        return 0;
    };
    // SAFETY: as in `ripht_sapi_finish_request_begin`.
    unsafe {
        contain_panic("finish_current_request", 0, || {
            get_context()
                .map_or(0, |ctx| c_int::from(ctx.finalize_response_early()))
        })
    }
}

/// SAPI `startup` callback invoked during `php_module_startup`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ripht_sapi_startup(
    _module: *mut ffi::sapi_module_struct,
) -> c_int {
    ffi::SUCCESS
}

/// SAPI `shutdown` callback invoked during `php_module_shutdown`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ripht_sapi_shutdown(
    _module: *mut ffi::sapi_module_struct,
) -> c_int {
    ffi::SUCCESS
}

/// The `Authorization` header of a web request, or null, for the registered
/// `activate` (`ripht_sapi_activate`, `csrc/ripht_sapi_shim.c`).
#[unsafe(no_mangle)]
pub extern "C" fn ripht_sapi_authorization() -> *const c_char {
    // SAFETY: PHP activates the SAPI while the request whose context owns the
    // returned string starts, or while modules start, without a context.
    unsafe {
        contain_panic("ripht_sapi_authorization", std::ptr::null(), || {
            get_context()
                .map_or(std::ptr::null(), |ctx| ctx.authorization_ptr())
        })
    }
}

/// SAPI `deactivate` callback invoked at the end of each PHP request.
#[unsafe(no_mangle)]
pub extern "C" fn ripht_sapi_deactivate() -> c_int {
    ffi::SUCCESS
}

/// Unbuffered write callback, called by `ripht_sapi_ub_write_entry` once the
/// headers are sent.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ripht_sapi_ub_write(
    str: *const c_char,
    str_length: usize,
) -> usize {
    // SAFETY: PHP supplies `str` for this callback and keeps its bytes valid
    // for `str_length` until the callback returns. The request context has the
    // same callback-scoped lifetime.
    unsafe {
        if str.is_null() || str_length == 0 {
            return 0;
        }

        contain_panic("ripht_sapi_ub_write", 0, || {
            let Some(ctx) = get_context() else {
                return 0;
            };

            let bytes =
                std::slice::from_raw_parts(str.cast::<u8>(), str_length);

            #[cfg(feature = "tracing")]
            trace!(bytes_written = str_length, "Output captured");

            ctx.write_output(bytes)
        })
    }
}

/// How PHP reacts to the write or flush that just ran: 0 for no reaction,
/// else a [`DeliveryRefusal`](super::server_context::DeliveryRefusal) value,
/// for the C entries to stop the script.
#[unsafe(no_mangle)]
pub extern "C" fn ripht_sapi_take_delivery_refusal() -> c_int {
    // SAFETY: called only from the `ub_write` and `flush` entries, inside the
    // active request whose context this is.
    unsafe {
        contain_panic("ripht_sapi_take_delivery_refusal", 0, || {
            get_context()
                .and_then(|ctx| ctx.take_delivery_refusal())
                .map_or(0, |refusal| refusal as c_int)
        })
    }
}

/// Flush output callback, called by `ripht_sapi_flush_entry` once the headers
/// are sent.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ripht_sapi_flush(_server_context: *mut c_void) {
    // SAFETY: PHP invokes this callback during an active serialized request;
    // the SAPI globals and request context remain valid through the call.
    unsafe {
        contain_panic("ripht_sapi_flush", (), || {
            #[cfg(feature = "tracing")]
            trace!("Flush called");

            let Some(ctx) = get_context() else {
                return;
            };

            ctx.flush();
        });
    }
}

/// SAPI `header_handler` callback deciding whether PHP adds a response header.
///
/// Suppresses headers once headers are already finalized or during CLI
/// requests (matching `php-cli`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ripht_sapi_header_handler(
    _sapi_header: *mut ffi::sapi_header_struct,
    _op: c_int,
    _sapi_headers: *mut ffi::sapi_headers_struct,
) -> c_int {
    // SAFETY: PHP invokes this callback during an active serialized request;
    // only the request-owned context is accessed, and it cannot escape.
    unsafe {
        contain_panic("ripht_sapi_header_handler", 0, || {
            let Some(ctx) = get_context() else {
                return ffi::SAPI_HEADER_ADD;
            };

            // php-cli keeps no headers (`sapi_cli_header_handler`).
            if ctx.headers_finalized() || ctx.is_cli() {
                return 0;
            }

            ffi::SAPI_HEADER_ADD
        })
    }
}

/// Send all response headers callback, called by
/// `ripht_sapi_send_headers_entry`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ripht_sapi_send_headers(
    sapi_headers: *mut ffi::sapi_headers_struct,
) -> c_int {
    // SAFETY: The null check validates `sapi_headers`; PHP owns the remaining
    // header list and keeps every traversed node valid for this callback.
    unsafe {
        if sapi_headers.is_null() {
            return ffi::SAPI_HEADER_SEND_FAILED;
        }

        contain_panic(
            "ripht_sapi_send_headers",
            ffi::SAPI_HEADER_SEND_FAILED,
            || {
                let Some(ctx) = get_context() else {
                    return ffi::SAPI_HEADER_SEND_FAILED;
                };

                let status = (*sapi_headers).http_response_code;
                // A CLI request starts with no response code, as php-cli's
                // does; its result still reads 200 unless the script set one.
                let status = if status == 0 && ctx.is_cli() {
                    200
                } else {
                    status
                };
                let status_code: u16 =
                    if !(HTTP_STATUS_MIN..=HTTP_STATUS_MAX).contains(&status) {
                        HTTP_STATUS_FALLBACK
                    } else {
                        status as u16
                    };

                if !ctx.start_headers(status_code) {
                    return ffi::SAPI_HEADER_SENT_SUCCESSFULLY;
                }

                // Iterate PHP's header list
                let mut elem = (*sapi_headers).headers.head;
                while !elem.is_null() {
                    let header_ptr =
                        (*elem).data.as_ptr() as *mut ffi::sapi_header_struct;
                    ripht_sapi_send_header(header_ptr, std::ptr::null_mut());
                    elem = (*elem).next;
                }

                ctx.finalize_headers();

                ffi::SAPI_HEADER_SENT_SUCCESSFULLY
            },
        )
    }
}

/// Send single response header callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ripht_sapi_send_header(
    sapi_header: *mut ffi::sapi_header_struct,
    _server_context: *mut c_void,
) {
    // SAFETY: The null checks validate PHP's header structure and byte buffer;
    // both remain PHP-owned and live until this callback returns.
    unsafe {
        if sapi_header.is_null() {
            return;
        }

        contain_panic("ripht_sapi_send_header", (), || {
            let Some(ctx) = get_context() else {
                return;
            };

            let header_ptr = (*sapi_header).header;
            let header_len = (*sapi_header).header_len;

            if header_ptr.is_null() || header_len == 0 {
                return;
            }

            let bytes =
                std::slice::from_raw_parts(header_ptr.cast::<u8>(), header_len);

            if let Some(h) = ResponseHeader::parse(bytes) {
                ctx.add_header(h);
            }
        });
    }
}

/// Read POST body callback. May be called multiple times.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ripht_sapi_read_post(
    buffer: *mut c_char,
    count_bytes: usize,
) -> usize {
    // SAFETY: The null check validates PHP's destination buffer, which is
    // writable for `count_bytes` during this callback. The context is active.
    unsafe {
        if buffer.is_null() || count_bytes == 0 {
            return 0;
        }

        contain_panic("ripht_sapi_read_post", 0, || {
            let Some(ctx) = get_context() else {
                return 0;
            };

            let slice = std::slice::from_raw_parts_mut(
                buffer.cast::<u8>(),
                count_bytes,
            );
            ctx.read_post(slice)
        })
    }
}

/// Read cookies callback. Returns pointer to Cookie header value.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ripht_sapi_read_cookies() -> *mut c_char {
    // SAFETY: PHP invokes this callback during the active request whose
    // context owns the returned cookie buffer.
    unsafe {
        contain_panic("ripht_sapi_read_cookies", std::ptr::null_mut(), || {
            let Some(ctx) = get_context() else {
                return std::ptr::null_mut();
            };
            ctx.cookie_data_ptr()
        })
    }
}

/// Register $_SERVER variables callback, called by
/// `ripht_sapi_register_server_variables_entry`. Registration stops at a
/// latched fatal error, which the entry re-raises.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ripht_sapi_register_server_variables(
    track_vars_array: *mut ffi::zval,
) {
    // SAFETY: The null check validates PHP's destination zval. Each name is a
    // C string and each value a byte slice, both owned by the request's
    // context, which outlives this callback; PHP copies `len` bytes of the
    // value, reading no terminator, before registration returns. PHP can warn
    // about a name, and the callbacks the script's error handler then reaches
    // share `ctx` with this one.
    unsafe {
        if track_vars_array.is_null() {
            return;
        }

        contain_panic("ripht_sapi_register_server_variables", (), || {
            let ctx = get_context();
            let cli = ctx.is_some_and(ServerContext::is_cli);
            if cli
                || RESOLVED_CONFIG
                    .get()
                    .is_some_and(|config| config.server_environment)
            {
                ffi::ripht_sapi_import_environment(track_vars_array);
            }
            if !cli {
                let sw = RESOLVED_CONFIG
                    .get()
                    .map(|c| c.server_software)
                    .unwrap_or("Ripht/unknown");
                register_var_static(track_vars_array, c"SERVER_SOFTWARE", sw);
            }

            let Some(ctx) = ctx else {
                return;
            };
            for (name, value) in ctx.server_vars() {
                ffi::ripht_sapi_register_variable(
                    name.as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    track_vars_array,
                );
            }
        });
    }
}

#[inline]
unsafe fn register_var_static(array: *mut ffi::zval, name: &CStr, value: &str) {
    // SAFETY: The caller supplies an active PHP array. Both C strings remain
    // live through the synchronous function, which copies their bytes.
    unsafe {
        if let Ok(value_cstr) = CString::new(value) {
            ffi::ripht_sapi_register_variable(
                name.as_ptr(),
                value_cstr.as_ptr(),
                value_cstr.as_bytes().len(),
                array,
            );
        }
    }
}

/// Writes the host's INI defaults into PHP's configuration before php.ini is
/// parsed over them; called by `ripht_sapi_ini_defaults`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ripht_sapi_apply_ini_defaults(
    configuration_hash: *mut c_void,
) {
    // SAFETY: PHP supplies its configuration table for this callback during
    // module startup; every key and value is a process-lifetime C string.
    unsafe {
        contain_panic("ripht_sapi_apply_ini_defaults", (), || {
            let Some(config) = RESOLVED_CONFIG.get() else {
                return;
            };
            for (key, value) in config.ini_defaults {
                ffi::ripht_sapi_ini_default(
                    configuration_hash,
                    key.as_ptr(),
                    key.as_bytes().len(),
                    value.as_ptr(),
                    value.as_bytes().len(),
                );
            }
        });
    }
}

/// Log message callback (errors, warnings, notices), called by
/// `ripht_sapi_log_message_entry`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ripht_sapi_log_message(
    message: *const c_char,
    syslog_type: c_int,
) {
    // SAFETY: A non-null `message` is a PHP-owned nul-terminated string valid
    // for this callback; the active request context has the same lifetime.
    unsafe {
        contain_panic("ripht_sapi_log_message", (), || {
            if message.is_null() {
                return;
            }

            let msg = CStr::from_ptr(message).to_string_lossy();

            // A message PHP logs outside a request, such as a startup warning,
            // has no other reader.
            if get_context().is_none_or(|ctx| ctx.log_to_stderr) {
                // `eprintln!` panics where stderr has no reader.
                let _ = writeln!(std::io::stderr(), "{msg}");
            }

            let message = ExecutionMessage::from_syslog(syslog_type, msg);

            #[cfg(feature = "tracing")]
            match message.level {
                SyslogLevel::Emergency
                | SyslogLevel::Alert
                | SyslogLevel::Critical
                | SyslogLevel::Error => {
                    error!(message = %message.message, "PHP error")
                }
                SyslogLevel::Warning => {
                    warn!(message = %message.message, "PHP warning")
                }
                SyslogLevel::Notice => {
                    info!(message = %message.message, "PHP notice")
                }
                SyslogLevel::Info => {
                    info!(message = %message.message, "PHP info")
                }
                SyslogLevel::Debug => {
                    debug!(message = %message.message, "PHP debug")
                }
            }

            if let Some(ctx) = get_context() {
                ctx.add_message(message);
            }
        });
    }
}

/// Get request time callback.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ripht_sapi_get_request_time(
    request_time: *mut c_double,
) -> c_int {
    // SAFETY: The null check validates PHP's writable `request_time` pointer,
    // which remains live until this callback returns.
    unsafe {
        if request_time.is_null() {
            return ffi::FAILURE;
        }

        contain_panic("ripht_sapi_get_request_time", ffi::FAILURE, || {
            use std::time::{SystemTime, UNIX_EPOCH};

            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);

            *request_time = now;
            ffi::SUCCESS
        })
    }
}

/// PHP's asking for an environment variable
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ripht_sapi_getenv(
    name: *const c_char,
    name_len: usize,
) -> *mut c_char {
    // SAFETY: PHP keeps `name` readable for `name_len` during this callback;
    // any returned pointer is owned by the active request context.
    unsafe {
        if name.is_null() || name_len == 0 {
            return std::ptr::null_mut();
        }

        contain_panic("ripht_sapi_getenv", std::ptr::null_mut(), || {
            let name_bytes =
                std::slice::from_raw_parts(name.cast::<u8>(), name_len);

            if let Some(ctx) = get_context()
                && let Some(ptr) = ctx.get_env(name_bytes)
            {
                return ptr as *mut c_char;
            }

            std::ptr::null_mut()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_callback_refuses_what_it_cannot_read() {
        let bytes = b"test".as_ptr().cast();

        // SAFETY: each callback checks its pointer or its length before it
        // reads, and no request is active.
        unsafe {
            assert_eq!(ripht_sapi_ub_write(std::ptr::null(), 10), 0);
            assert_eq!(ripht_sapi_ub_write(bytes, 0), 0);
            assert_eq!(
                ripht_sapi_get_request_time(std::ptr::null_mut()),
                ffi::FAILURE
            );
            assert_eq!(
                ripht_sapi_send_headers(std::ptr::null_mut()),
                ffi::SAPI_HEADER_SEND_FAILED
            );
        }
        assert!(!finish_current_request());
    }

    #[test]
    fn a_status_code_outside_http_is_sent_as_500() {
        for code in [-1, 99_999] {
            let context = ServerContext::new();
            let mut headers = ffi::sapi_headers_struct {
                http_response_code: code,
                ..Default::default()
            };

            // SAFETY: `context` outlives the call, and the pointer to it is
            // cleared before it drops. The header list is empty.
            let sent = unsafe {
                ffi::sapi_globals.server_context =
                    std::ptr::from_ref(&context) as *mut c_void;
                let sent = ripht_sapi_send_headers(&mut headers);
                ffi::sapi_globals.server_context = std::ptr::null_mut();

                sent
            };

            assert_eq!(sent, ffi::SAPI_HEADER_SENT_SUCCESSFULLY);
            assert_eq!(context.status_code(), 500, "{code}");
        }
    }
}
