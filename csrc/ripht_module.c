/* Ripht's PHP module entry.
 *
 * This owns process-lifetime Zend registrations: the function observer and
 * the private resource destructor that restores invocation-owned stdio before
 * resource shutdown. `zend_observer_fcall_register()` may only be called from
 * a module MINIT, and resource types belong to a module number. Confirmed
 * against php-src
 * `main/main.c`: `zend_observer_startup()` at :2230, the additional module is
 * registered at :2342, MINITs run at :2354, and `zend_observer_post_startup()`
 * freezes handle offsets at :2380.
 *
 * The entry is defined in C rather than Rust, and that is not a style choice.
 * `STANDARD_MODULE_HEADER` expands to `ZEND_MODULE_API_NO`, `ZEND_DEBUG`,
 * `USING_ZTS` and `ZEND_MODULE_BUILD_ID` -- compile-time macros only the
 * compiler holding php-src's headers can produce. And a wrong layout does not
 * fail safely: `zend_register_module_ex` (Zend/zend_API.c) checks dependencies
 * and duplicate names, but the api/debug/zts/build-id comparison lives in
 * `php_load_extension` and fires only for dlopen'd modules. A hand-rolled Rust
 * struct with a shifted field would therefore be *accepted*, and
 * `zend_startup_module_ex` would then call `module->module_startup_func` read
 * from whatever offset Rust happened to place there -- an indirect jump through
 * a garbage pointer during boot, in every process, before any test runs.
 *
 * The entry is also deliberately non-const and file-scope: `zend_hash_add_ptr`
 * stores the pointer, and `zend_startup_module_ex` writes `module_started`,
 * `module_number` and `type` back through it.
 */

#include <main/php.h>

#include "ripht_tracer.h"

int ripht_sapi_register_stdio_cleanup_resource(int module_number);

/* Proof that MINIT ran. Rust asserts on this after `php_module_startup`
 * returns, which converts "the module was silently never registered" -- the
 * failure mode with no symptom -- into a loud one. */
static int ripht_minit_calls = 0;

static PHP_MINIT_FUNCTION(ripht) {
    (void) type;
    ripht_minit_calls += 1;
    if (ripht_sapi_register_stdio_cleanup_resource(module_number) == FAILURE) {
        return FAILURE;
    }
    /* The only window in which `zend_observer_fcall_register` is legal. Whether
     * it actually registers depends on a capability the host set before
     * `php_module_startup`; declining is silent here and reported to Rust
     * afterwards. */
    ripht_tracer_minit();
    /* Returning FAILURE here kills the process. `zend_startup_module_ex`
     * (Zend/zend_API.c) answers it with `zend_error_noreturn(E_CORE_ERROR, ...)`,
     * and `zend_startup_modules` runs from `php_module_startup` under no
     * `zend_try` — Rust calls `php_module_startup` with no bailout target
     * installed either — so `_zend_bailout` (Zend/zend.c) takes its
     * `!EG(bailout)` branch and calls `exit(-1)`. The stdio resource type is a
     * required cleanup primitive, so its registration failure is fatal. The
     * optional tracer records refusal in a static and reports SUCCESS; Rust
     * reads that static after `php_module_startup` returns. */
    return SUCCESS;
}

static PHP_MSHUTDOWN_FUNCTION(ripht) {
    (void) type;
    (void) module_number;
    /* Where the tracer's arenas are released. Reachable on the engine's error
     * paths only because startup failures after `php_module_startup` succeeds
     * now run `php_module_shutdown` rather than tearing down as if it had
     * failed. */
    ripht_tracer_mshutdown();
    return SUCCESS;
}

/* `functions` is deliberately NULL. Native functions continue to arrive through
 * `sapi_module.additional_functions`, which is where they have always been --
 * moving them here would change registration order and module attribution for
 * every existing native, which is unrelated blast radius. */
static zend_module_entry ripht_module = {
    STANDARD_MODULE_HEADER,
    "ripht",
    NULL,
    PHP_MINIT(ripht),
    PHP_MSHUTDOWN(ripht),
    NULL,
    NULL,
    NULL,
    RIPHT_VERSION,
    STANDARD_MODULE_PROPERTIES,
};

zend_module_entry *ripht_sapi_module_entry(void) {
    return &ripht_module;
}

int ripht_sapi_minit_calls(void) {
    return ripht_minit_calls;
}
