/* Ripht's PHP module entry.
 *
 * This owns process-lifetime Zend registrations: the function observer, the
 * private resource destructor that restores invocation-owned stdio before
 * resource shutdown, the internal classes the host configured, and the host's
 * startup hook.
 * `zend_observer_fcall_register()` may only be called from a module MINIT,
 * resource types belong to a module number, and internal classes are
 * registered only while modules start. In php-src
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

/* Classes the host configured before startup (`native::configure_classes`).
 * Internal classes may only be registered while modules start, so MINIT is the
 * window. The layout matches `RawClass` in `src/sapi/native/class.rs`, and the
 * table and every pointer in it have process lifetime. */
typedef struct {
    const char *name;
    size_t name_len;
    const zend_function_entry *methods;
} ripht_class_def;

const ripht_class_def *ripht_pending_classes(size_t *count);

/* The host's startup hook (`native::configure_startup`), or NULL. */
typedef void (*ripht_startup_hook_fn)(void);
ripht_startup_hook_fn ripht_startup_hook(void);

/* The 1-based position of the class refused for a taken name; 0 when none was.
 * Rust reads it after `php_module_startup` and fails startup with
 * `SapiError::NativeClassCollision`. */
static size_t ripht_class_refused = 0;

/* Registers the configured classes as internal classes holding only static
 * methods: final and abstract, so `new` fails while static calls work (the
 * pairing is legal for internal classes), with no dynamic properties and no
 * serialization.
 *
 * A name already in the class table stops registration:
 * `zend_register_internal_class_ex` (Zend/zend_API.c
 * `do_register_internal_class`) stores with `zend_hash_update_ptr`, so
 * registering it would silently replace a core or extension class. The table
 * holds what registered before this MINIT: the core and every statically built
 * extension, since Ripht's module is the additional module registered last. A
 * Zend extension or `dl()` that declares a class afterwards is not covered.
 * Rust rejects names repeated inside the table before startup, and this check
 * would catch them too. */
static void ripht_register_pending_classes(void) {
    size_t count = 0;
    const ripht_class_def *defs = ripht_pending_classes(&count);

    for (size_t i = 0; i < count; i++) {
        if (zend_hash_str_find_ptr_lc(CG(class_table), defs[i].name, defs[i].name_len) != NULL) {
            ripht_class_refused = i + 1;
            return;
        }

        zend_class_entry ce;
        INIT_CLASS_ENTRY_EX(ce, defs[i].name, defs[i].name_len, defs[i].methods);
        zend_class_entry *registered = zend_register_internal_class_ex(&ce, NULL);
        registered->ce_flags |= ZEND_ACC_FINAL
            | ZEND_ACC_EXPLICIT_ABSTRACT_CLASS
            | ZEND_ACC_NO_DYNAMIC_PROPERTIES
            | ZEND_ACC_NOT_SERIALIZABLE;
    }
}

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
    /* A refused class is recorded, not returned as FAILURE: that would end the
     * process (see below), and a name collision is the host's error to report. */
    ripht_register_pending_classes();
    /* The host's hook runs last, so it sees its own classes registered. It is
     * skipped when a class was refused: startup is failing and the engine is
     * about to shut down. */
    ripht_startup_hook_fn hook = ripht_startup_hook();
    if (hook != NULL && ripht_class_refused == 0) {
        hook();
    }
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
    /* Where the tracer's arenas are released. Also reached on the engine's
     * error paths: a startup failure after `php_module_startup` succeeds runs
     * `php_module_shutdown`, not a teardown that assumes startup failed. */
    ripht_tracer_mshutdown();
    return SUCCESS;
}

/* `functions` is deliberately NULL. Native functions arrive through
 * `sapi_module.additional_functions`; registering them here would change their
 * registration order and module attribution. */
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

size_t ripht_native_class_refused(void) {
    return ripht_class_refused;
}

/* Whether `CG(class_table)` holds a class named `name` (`len` bytes, ASCII
 * case-insensitive, no leading `\`). The compiler's table is live from module
 * startup on, unlike `EG(class_table)`, which `init_executor` assigns only when
 * the first request starts, so this is safe inside a host startup hook. */
int ripht_class_declared(const char *name, size_t len) {
    return zend_hash_str_find_ptr_lc(CG(class_table), name, len) != NULL;
}
