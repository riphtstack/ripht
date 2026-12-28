#ifndef RIPHT_BAILOUT_H
#define RIPHT_BAILOUT_H

#include <stdbool.h>

/* A fatal error ends PHP code with `zend_bailout()`, a longjmp to the nearest
 * `zend_try`. A longjmp across a Rust frame skips that frame's destructors,
 * the engine claim among them, so Rust never calls into code that can run user
 * PHP. Such a call either happens in C, above Rust, or is caught in C and
 * latched here; Rust then returns normally and the nearest C frame above it,
 * a native's trampoline or the C caller, re-raises the bailout. PHP code must
 * not go on before that: the bailout cleared `EG(current_execute_data)`.
 *
 * One latch serves the process: the engine runs one request at a time.
 *
 * A C function that runs user PHP while a native holds the engine also calls
 * `zend_fiber_switch_block()` before its `zend_try` and
 * `zend_fiber_switch_unblock()` after its `zend_end_try()`, which a return and
 * a fatal error both reach. Rust's engine entries must end in the reverse order
 * they began, and PHP code suspending its fiber mid-call would let two calls end
 * out of order. A switch there throws PHP's `FiberError` instead. */

/* Every place where Rust returns to C with PHP code possibly above it.
 *
 * These call `ripht_bailout_resume()` once Rust returned, because a guarded
 * call can latch there. Any host code makes one through `Engine::set_ini`,
 * whose warning runs the script's error handler; a native also makes one to
 * throw or to finish the response.
 * - `ripht_owned_trampoline`, `ripht_raw_trampoline`: the host's natives.
 * - `ripht_sapi_ub_write_entry`, `ripht_sapi_flush_entry`,
 *   `ripht_sapi_send_headers_entry`, `ripht_fastcgi_finish_request`: the host's
 *   response sink and flush callback.
 * - `ripht_sapi_log_message_entry`: the host's `tracing` subscriber.
 * - `ripht_compile_file`: the host's compile transforms.
 * - `ripht_native_object_free`: the `Drop` of a value the host stored.
 * - `ripht_sapi_register_server_variables_entry`: Ripht's own guarded calls.
 *
 * These have nothing to re-raise. They run none of that host code and make no
 * guarded call:
 * - `sapi_module`'s `startup`, `shutdown`, `deactivate`, `header_handler`,
 *   `send_header`, `read_post`, `read_cookies`, `get_request_time` and
 *   `getenv`.
 * - `ripht_sapi_authorization`, `ripht_sapi_finish_request_begin`,
 *   `ripht_sapi_take_delivery_refusal`, `ripht_compile_transform_identity`,
 *   `ripht_transformed_release`.
 *
 * Nor have these, which run while modules start, before any PHP code:
 * `ripht_sapi_apply_ini_defaults`, `ripht_startup_hook` and the hook it
 * returns, `ripht_pending_classes`, `ripht_startup_ini_accepted`,
 * `ripht_bind_owned_natives`.
 *
 * `visit_array_value` and `visit_map_value` return to a C loop that Rust
 * called, so one of the functions above still follows. */

bool ripht_bailout_latched(void);
void ripht_bailout_latch(void);
void ripht_bailout_clear(void);

/* Re-raises a latched bailout, clearing the latch; returns when none is. */
void ripht_bailout_resume(void);

#endif
