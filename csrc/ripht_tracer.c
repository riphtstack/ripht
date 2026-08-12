/* Ripht's per-function tracer.
 *
 * The mechanism was proved in `ripht-spikes/tracer-rig` and measured across
 * `observer-findings-2026-08-07` Q1-Q14. Two of those findings shape every line
 * below and are worth restating where they bite:
 *
 *   A function is *declined* by returning `{NULL, NULL}` from the init handler,
 *   which the engine then caches for the rest of the request. Installing real
 *   handlers and testing a flag inside them instead costs roughly 25 times as
 *   much for the same nothing, because the engine has already paid full
 *   dispatch by the time the handler runs.
 *
 *   The init handler runs once per distinct function *per request*, and
 *   allocating in it was the single largest cost increment measured. So nothing
 *   here allocates on that path.
 */

#include <main/php.h>
#include <Zend/zend_observer.h>

#include "ripht_tracer.h"

/* Written before `php_module_startup`; read by MINIT from inside it. */
static int rt_capability = 0;

/* Written by MINIT; read by Rust after `php_module_startup` returns.
 *
 * Narrower than it looks, and worth stating: `zend_observer_fcall_register`
 * returns void, so this is set unconditionally after calling it. The flag
 * distinguishes "MINIT never ran" and "the capability never reached C" — both
 * genuinely catchable, and both proven catchable by severing the path — from a
 * successful registration. It cannot detect an engine-side refusal, because
 * the engine does not report one. */
static int rt_registered = 0;

/* The init handler.
 *
 * The engine asks about every function it is about to run for the first time
 * this request, and caches the answer in that function's observer slot. That
 * answer is re-made every request — the slot lives in the op_array run-time
 * cache, which `zend_activate` zeroes — which is what lets selection change on
 * a live process with no invalidation logic.
 *
 * Selects nothing yet. Pattern matching lands with the tree; until then this is
 * the registered-but-declining path, whose whole job is to cost the floor.
 */
static zend_observer_fcall_handlers rt_init(zend_execute_data *execute_data) {
    zend_observer_fcall_handlers declined = {NULL, NULL};

    (void) execute_data;
    return declined;
}

void ripht_tracer_set_capability(int enabled) {
    rt_capability = (enabled != 0);
}

void ripht_tracer_minit(void) {
    if (!rt_capability) {
        return;
    }
    zend_observer_fcall_register(rt_init);
    rt_registered = 1;
}

int ripht_tracer_registered(void) {
    return rt_registered;
}
