#ifndef RIPHT_BAILOUT_H
#define RIPHT_BAILOUT_H

#include <stdbool.h>

/* A fatal error ends PHP code with `zend_bailout()`, a longjmp to the nearest
 * `zend_try`. A longjmp across a Rust frame skips that frame's destructors,
 * the engine claim among them, so Rust never calls into code that can run user
 * PHP. Such a call either happens in C, above Rust, or is caught in C and
 * latched here; Rust then returns normally and the nearest C frame above it,
 * or a Rust frame with nothing left to drop, re-raises the bailout.
 *
 * One latch serves the process: the engine runs one request at a time. */

bool ripht_bailout_latched(void);
void ripht_bailout_latch(void);
void ripht_bailout_clear(void);

/* Re-raises a latched bailout, clearing the latch; returns when none is. */
void ripht_bailout_resume(void);

#endif
