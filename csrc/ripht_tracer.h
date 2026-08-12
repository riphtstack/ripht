/* Ripht's per-function tracer — the C surface Rust consumes.
 *
 * Everything needing php-src macros or struct layout lives on the C side of
 * this header; Rust holds policy, rendering, and ownership of drained data.
 */

#ifndef RIPHT_TRACER_H
#define RIPHT_TRACER_H

#include <stddef.h>

/* ---- boot ---------------------------------------------------------------
 *
 * `zend_observer_fcall_register` is legal only from a module MINIT, and MINIT
 * runs *inside* `php_module_startup`. So the capability decision has to be
 * visible to C before that call is made, and cannot be revisited after it.
 */

/* Set before `php_module_startup`. Non-zero asks MINIT to register. */
void ripht_tracer_set_capability(int enabled);

/* Called from the module's MINIT. Never fails loudly: returning FAILURE from a
 * MINIT is answered with `zend_error_noreturn(E_CORE_ERROR, ...)`, a bailout
 * that longjmps past every Rust frame in the boot path. A refusal is recorded
 * here and read by Rust after `php_module_startup` returns. */
void ripht_tracer_minit(void);

/* Non-zero once the observer is registered. Rust compares this against the
 * requested capability after startup, which turns a silent non-registration —
 * a tracer that records nothing forever, with no symptom — into a typed error. */
int ripht_tracer_registered(void);

#endif /* RIPHT_TRACER_H */
