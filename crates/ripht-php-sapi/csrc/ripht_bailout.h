#ifndef RIPHT_BAILOUT_H
#define RIPHT_BAILOUT_H

#include <stdbool.h>

/* A fatal error ends PHP code with `zend_bailout()`, a longjmp to the nearest
 * `zend_try`. A longjmp across a Rust frame skips that frame's destructors,
 * the engine claim among them, so Rust never calls into code that can run user
 * PHP. Such a call either happens in C, above Rust, or is caught in C and
 * latched here; Rust then returns normally and the nearest C frame above it,
 * a native's trampoline or the C caller, re-raises the bailout.
 *
 * One latch serves the process: the engine runs one request at a time.
 *
 * A C function that runs user PHP while a native holds the engine also calls
 * `zend_fiber_switch_block()` before its `zend_try` and
 * `zend_fiber_switch_unblock()` after its `zend_end_try()`, which a return and
 * a fatal error both reach. Rust's engine entries must end in the reverse order
 * they began, and PHP code suspending its fiber mid-call would let two calls end
 * out of order. A switch there throws PHP's `FiberError` instead. */

bool ripht_bailout_latched(void);
void ripht_bailout_latch(void);
void ripht_bailout_clear(void);

/* Re-raises a latched bailout, clearing the latch; returns when none is. */
void ripht_bailout_resume(void);

#endif
